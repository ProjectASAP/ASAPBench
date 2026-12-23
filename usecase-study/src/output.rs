use aqpbm_core::harness::machine::MachineDescription;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::accuracy::{Labels, Scores};

pub const OUTPUT_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Answer {
    pub time: i64,
    pub series: Labels,
    pub value: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exact_plan: Option<Scores>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TruthCell {
    pub time: i64,
    pub series: Labels,
    pub scores: Option<Scores>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanevalOutput {
    pub schema_version: u32,
    pub use_case: String,
    pub arm: Value,
    pub planner_rev: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harness_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<MachineDescription>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub benchmark_settings: Option<aqpbm_core::settings::SettingValues>,
    pub samples: usize,
    pub queries: Vec<PlanevalQuery>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PlanevalQuery {
    Ran(PlannedQuery),
    Unsupported(UnsupportedQuery),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnsupportedQuery {
    pub id: String,
    pub promql: String,
    pub unsupported: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedQuery {
    pub id: String,
    pub promql: String,
    pub unit: String,
    pub threshold: Option<f64>,
    pub plan: Value,
    pub evaluations: usize,
    pub evaluation_seconds: f64,
    pub views_refreshed: usize,
    pub reference_disagreements: Option<usize>,
    pub answers: Vec<Answer>,
    pub computed_truth: Option<Vec<TruthCell>>,
    pub costs: Vec<PlanevalCost>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlanevalCost {
    pub time: i64,
    pub refresh_seconds: f64,
    pub samples_ingested: usize,
    pub query_seconds: f64,
    pub compile_seconds: f64,
    #[serde(default)]
    pub raw_batch_seconds: f64,
    pub samples_read_at_query: usize,
    #[serde(default)]
    pub raw_label_bytes_read_at_query: usize,
    pub state_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_job: Option<JobMeasurement>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_job: Option<JobMeasurement>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobMeasurement {
    pub core: Option<usize>,
    pub runs: u32,
    pub busy_before: Option<f64>,
    pub busy_after: Option<f64>,
    pub marks: Vec<String>,
}
