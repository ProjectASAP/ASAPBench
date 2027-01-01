//! What an AsapDB workload file does not say about its data, in an optional
//! second file: how the values of a metric are spread.
//!
//! ```
//! use aqpbm_datagen::data_description::DataDescription;
//!
//! let description: DataDescription = serde_json::from_str(r#"{
//!   "metrics": {
//!     "latency": {
//!       "values": {"kind": "log_normal", "median": 50.0, "sigma": 0.5, "seed": 1}
//!     },
//!     "requests_total": {
//!       "values": {"kind": "zipf", "skewness": 1.1, "population_size": 1000, "seed": 1},
//!       "series_skewness": 0.5
//!     }
//!   }
//! }"#).unwrap();
//! assert_eq!(description.metrics.len(), 2);
//! ```
//!
//! What the workload file says stays as it is:
//! [`workload_metrics`](crate::workload_metrics::workload_metrics) refuses a
//! description that contradicts it.

use std::collections::BTreeMap;

use serde::Deserialize;

use crate::dist::DataDistribution;

/// The file. The default describes nothing.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataDescription {
    /// Per metric of the workload; a histogram is named without `_bucket`.
    #[serde(default)]
    pub metrics: BTreeMap<String, MetricDescription>,
}

/// One metric. What is left out is as without a description.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MetricDescription {
    /// A gauge's values, or how much a counter grows per sample, in whole
    /// numbers. Not for histograms. A gauge that the workload declares
    /// `non_positive` gets these values with a minus sign, so describe them
    /// without one.
    #[serde(default)]
    pub values: Option<DataDistribution>,
    /// Makes some series larger than others: of `n` series, the values of
    /// number `i` are multiplied by `(n / i)^series_skewness`, rounded to a
    /// whole number. 0 makes all the same.
    #[serde(default)]
    pub series_skewness: Option<f64>,
}
