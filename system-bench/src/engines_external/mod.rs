//! Runs ASAPPlanner plan files on external engines.
//!
//! [`plan_file`] reads an ASAPPlanner plan file (`InstallablePlan`, wire
//! version 15). [`clickhouse`] translates it into ClickHouse tables,
//! materialized views and one SQL query per query root;
//! [`victoriametrics`] into VictoriaMetrics stream aggregation and one
//! MetricsQL query per query root, which [`victoriametrics_server`] runs on a
//! real server. A translator is the
//! capability check: a node it has no rule for is refused with
//! [`TranslationError::UnsupportedShape`], and a rule that changes the
//! planner's guarantee is recorded as a [`Substitution`].
//!
//! The deployment-capabilities files under `capabilities/` tell the planner
//! what each engine can run; their README gives the evidence per entry.

pub mod asapquery_backend_server;
pub mod asapquery_precompute_engine_server;
pub mod asapquery_server;
pub mod clickhouse;
pub mod clickhouse_connection;
pub mod clickhouse_query_text;
pub mod clickhouse_server;
pub mod druid_sql;
pub mod duckdb_command_line;
mod kept_process;
pub mod pilotdb;
pub mod plan_file;
pub mod postgresql_command_line;
mod restart_command;
pub mod server_cgroup;
pub mod victoriametrics;
pub mod victoriametrics_cluster;
pub mod victoriametrics_promql_rates;
pub mod victoriametrics_server;

use plan_file::{PlanFile, Timing};

pub(crate) fn parse_setting(text: &str) -> Result<(String, String), String> {
    match text.split_once('=') {
        Some((name, value)) if !name.is_empty() => Ok((name.to_string(), value.to_string())),
        _ => Err(format!("'{text}' is not name=value")),
    }
}

pub(crate) fn settings_object(settings: &[(String, String)]) -> serde_json::Value {
    settings
        .iter()
        .map(|(name, value)| (name.clone(), serde_json::Value::from(value.as_str())))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// A node's position in the plan file's DAG.
pub type NodeId = usize;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TranslationError {
    /// The file is of another plan-file wire version, or has none.
    #[error("plan file wire version {found:?}; this reader supports {supported}")]
    UnsupportedWireVersion { found: Option<u32>, supported: u32 },
    /// A standalone scalar query (no node), which no translator runs.
    #[error("query {query_index} is a standalone scalar query")]
    UnsupportedScalarQuery { query_index: usize },
    /// A node the translator has no rule for.
    #[error("node {node}: no translation for {reason}")]
    UnsupportedShape { node: NodeId, reason: String },
    /// The file is not a plan of the supported wire version.
    #[error("malformed plan file: {reason}")]
    MalformedPlan { reason: String },
}

/// A translation rule whose result differs from the planner's semantics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Substitution {
    pub node: NodeId,
    pub rule: String,
    pub guarantee_difference: String,
}

/// A query-time node two or more readers share in the plan: the engine
/// recomputes it for each reader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharingLost {
    pub node: NodeId,
    pub readers: Vec<NodeId>,
}

impl SharingLost {
    /// The query-time nodes of `plan` that two or more readers share, e.g.
    /// node 1 (a raw-sample range) read by three quantile nodes.
    pub fn of_plan(plan: &PlanFile) -> Vec<SharingLost> {
        plan.nodes
            .iter()
            .filter(|node| node.timing == Timing::QueryTime)
            .filter_map(|node| {
                let readers = plan.readers_of(node.id);
                (readers.len() >= 2).then_some(SharingLost {
                    node: node.id,
                    readers,
                })
            })
            .collect()
    }
}
