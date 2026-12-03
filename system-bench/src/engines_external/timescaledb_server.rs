//! A PostgreSQL server with TimescaleDB and the TimescaleDB Toolkit as an
//! engine under test for periodic queries (`--engine postgresql`), started
//! by `scripts/extbench-up-timescaledb.sh`.
//!
//! Each arm is a query-text arm (a variant with `"plans": false`): the
//! adapter reads each workload query's PromQL text and writes its SQL itself.
//! The variant name says how the queries run:
//!
//! | variant | `quantile_over_time` | other functions |
//! |---|---|---|
//! | `timescaledb.hypertable` | `percentile_cont` over the raw rows | plain SQL over the raw rows |
//! | `timescaledb.continuous-aggregate` | `array_agg` per bucket, `percentile_cont` over the window's values | `sum`/`count`/`min`/`max` per bucket; `counter_agg` per bucket for `rate`/`increase` |
//! | `timescaledb.uddsketch` | `approx_percentile` of `uddsketch(200, 0.001, value)` over the raw rows | as `timescaledb.hypertable` |
//! | `timescaledb.tdigest` | `approx_percentile` of `tdigest(100, value)` over the raw rows | as `timescaledb.hypertable` |
//! | `timescaledb.continuous-aggregate.uddsketch` | `uddsketch(200, 0.001, value)` per bucket, `rollup` over the window | as `timescaledb.continuous-aggregate` |
//! | `timescaledb.continuous-aggregate.tdigest` | `tdigest(100, value)` per bucket, `rollup` over the window | as `timescaledb.continuous-aggregate` |
//!
//! The first two are exact; the sketch variants report each sketch as a
//! substitution. No variant uses `hyperloglog`: it counts distinct values,
//! and no PromQL function of the periodic suites does.
//!
//! Queries: `[sum|avg|min|max|count [by (l, ...)]] (f(metric[d]))`, with
//! `f` one of `sum_over_time`, `count_over_time`, `avg_over_time`,
//! `min_over_time`, `max_over_time`, `rate`, `increase`, or
//! `quantile_over_time(φ, metric[d])` with `φ` in [0, 1]. Any other text
//! (label matchers, `offset`, `without`, other functions) is refused at
//! install. Semantics are PromQL's: the window is `(T − d, T]`; the quantile
//! interpolates linearly at rank `φ · (n − 1)` (`percentile_cont`); `rate`
//! and `increase` follow Prometheus `extrapolatedRate` (v3.15.1, as the
//! ClickHouse translator's query-time rate) over at least 2 samples; an
//! aggregation over no series answers nothing. Answers are keyed by the
//! series' labels without `__name__`, or by the `by` labels with empty values
//! left out.
//!
//! Storage: each install has its own schema `bench_<pid>_<n>`, with one
//! hypertable per metric the queries read (`ts timestamptz`, `value float8`,
//! `series text`: the full label map as compact JSON, and one text column
//! per `by` label). A chunk is one binary `COPY` per metric. Example:
//! `sum by (job) (rate(requests_total[1m]))` reads `"requests_total"` with
//! columns `ts, value, series, job`.
//!
//! Continuous aggregates: one per query, over buckets of `b = gcd(d,
//! evaluation interval)`, bucketed by `time_bucket(b, ts, "offset" => 1 µs)`
//! so a bucket is `(k·b, (k+1)·b]` at the microsecond resolution of
//! `timestamptz`, left-open like the window. Real-time aggregation is off
//! (`timescaledb.materialized_only = true`) and no refresh policy runs:
//! every ingest step ends with `refresh_continuous_aggregate` over the
//! step's buckets, so an evaluation reads complete materialized buckets
//! only, answers exactly, and the refresh is ingest CPU. The raw hypertable
//! stays: TimescaleDB refreshes a continuous aggregate from it.
//!
//! CPU and memory: the server's container cgroup, read on this host or over
//! SSH. PostgreSQL keeps no per-query CPU counter, so [`StepReport`] carries
//! only each query's wall time as the client saw it.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use aqpbm_core::harness::cgroup::CgroupSource;
use aqpbm_core::harness::engine::{
    Answers, ArmSpec, CpuAccounting, EngineDescription, EngineError, EngineUnderTest, Footprint,
    InstalledArm, PlanSummary, QueryLanguage, SampleChunk, SeriesLabels, StepReport, WorkloadSpec,
};
use aqpbm_core::harness::protocol::Protocol;
use postgres::binary_copy::BinaryCopyInWriter;
use postgres::types::{ToSql, Type};
use postgres::{Client, NoTls};

use super::server_cgroup::ServerCgroupOptions;

/// The column of a series' identity: its label map as compact JSON.
const SERIES: &str = "series";
/// Column names of the source tables that a label may not take.
const SAMPLE_COLUMNS: [&str; 3] = ["ts", "value", SERIES];
/// `uddsketch(size, max_error, value)`: the toolkit's `percentile_agg`
/// defaults.
const UDDSKETCH: &str = "uddsketch(200, 0.001, value)";
/// `tdigest(buckets, value)`.
const TDIGEST: &str = "tdigest(100, value)";

/// Where the queries' state lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// Every query reads the raw hypertable.
    QueryTime,
    /// Every query reads its own continuous aggregate.
    ContinuousAggregate,
}

/// How `quantile_over_time` is computed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuantileMethod {
    Exact,
    UddSketch,
    TDigest,
}

/// How an arm runs its queries, from its variant name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mode {
    pub placement: Placement,
    pub quantile: QuantileMethod,
}

/// Every variant name the adapter runs, with its mode.
pub const VARIANTS: [(&str, Mode); 6] = [
    (
        "timescaledb.hypertable",
        Mode {
            placement: Placement::QueryTime,
            quantile: QuantileMethod::Exact,
        },
    ),
    (
        "timescaledb.continuous-aggregate",
        Mode {
            placement: Placement::ContinuousAggregate,
            quantile: QuantileMethod::Exact,
        },
    ),
    (
        "timescaledb.uddsketch",
        Mode {
            placement: Placement::QueryTime,
            quantile: QuantileMethod::UddSketch,
        },
    ),
    (
        "timescaledb.tdigest",
        Mode {
            placement: Placement::QueryTime,
            quantile: QuantileMethod::TDigest,
        },
    ),
    (
        "timescaledb.continuous-aggregate.uddsketch",
        Mode {
            placement: Placement::ContinuousAggregate,
            quantile: QuantileMethod::UddSketch,
        },
    ),
    (
        "timescaledb.continuous-aggregate.tdigest",
        Mode {
            placement: Placement::ContinuousAggregate,
            quantile: QuantileMethod::TDigest,
        },
    ),
];

impl Mode {
    pub fn of_variant(name: &str) -> Result<Mode, EngineError> {
        VARIANTS
            .iter()
            .find(|(variant, _)| *variant == name)
            .map(|(_, mode)| *mode)
            .ok_or_else(|| {
                let names: Vec<&str> = VARIANTS.iter().map(|(variant, _)| *variant).collect();
                EngineError(format!(
                    "variant {name}: engine postgresql runs only the variants {}",
                    names.join(", ")
                ))
            })
    }
}

/// A PromQL range function.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RangeFunction {
    SumOverTime,
    CountOverTime,
    AvgOverTime,
    MinOverTime,
    MaxOverTime,
    QuantileOverTime(f64),
    Rate,
    Increase,
}

/// A PromQL aggregation operator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggregation {
    Sum,
    Avg,
    Min,
    Max,
    Count,
}

/// A query of the subset in the module docs, e.g. `sum by (job)
/// (rate(requests_total[1m]))`.
#[derive(Debug, Clone, PartialEq)]
pub struct RangeQuery {
    /// The outer aggregation and its `by` labels, if any.
    pub aggregation: Option<(Aggregation, Vec<String>)>,
    pub function: RangeFunction,
    pub metric: String,
    pub range_ms: u64,
}

/// Parses `text` as a query of the subset in the module docs.
pub fn parse_query(text: &str) -> Result<RangeQuery, String> {
    let mut parser = Parser { text, at: 0 };
    let query = parser.query()?;
    parser.skip_space();
    if parser.at != text.len() {
        return Err(format!("unexpected '{}'", &text[parser.at..]));
    }
    Ok(query)
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
}

impl Parser<'_> {
    fn skip_space(&mut self) {
        while self.text[self.at..].starts_with(char::is_whitespace) {
            self.at += self.text[self.at..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
        }
    }

    fn expect(&mut self, symbol: char) -> Result<(), String> {
        self.skip_space();
        if self.text[self.at..].starts_with(symbol) {
            self.at += 1;
            Ok(())
        } else {
            Err(format!(
                "expected '{symbol}' at '{}'",
                &self.text[self.at..]
            ))
        }
    }

    fn name(&mut self) -> Result<String, String> {
        self.skip_space();
        let rest = &self.text[self.at..];
        let length = rest
            .char_indices()
            .find(|&(i, c)| {
                !(c.is_ascii_alphabetic() || c == '_' || c == ':' || (i > 0 && c.is_ascii_digit()))
            })
            .map_or(rest.len(), |(i, _)| i);
        if length == 0 {
            return Err(format!("expected a name at '{rest}'"));
        }
        self.at += length;
        Ok(rest[..length].to_string())
    }

    fn number(&mut self) -> Result<f64, String> {
        self.skip_space();
        let rest = &self.text[self.at..];
        let length = rest
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(rest.len());
        let number = rest[..length]
            .parse()
            .map_err(|_| format!("expected a number at '{rest}'"))?;
        self.at += length;
        Ok(number)
    }

    /// A duration such as `1m`, `90s` or `1h30m`, in ms.
    fn duration(&mut self) -> Result<u64, String> {
        self.skip_space();
        let start = self.at;
        let mut total_ms = 0u64;
        loop {
            let rest = &self.text[self.at..];
            let digits = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            if digits == 0 {
                break;
            }
            let count: u64 = rest[..digits]
                .parse()
                .map_err(|_| format!("duration '{rest}'"))?;
            let unit_text = &rest[digits..];
            let (unit_ms, unit_length) = [
                ("ms", 1),
                ("s", 1_000),
                ("m", 60_000),
                ("h", 3_600_000),
                ("d", 86_400_000),
            ]
            .into_iter()
            .find(|(unit, _)| unit_text.starts_with(unit))
            .map(|(unit, ms)| (ms, unit.len()))
            .ok_or_else(|| format!("duration without a unit at '{rest}'"))?;
            total_ms += count * unit_ms;
            self.at += digits + unit_length;
        }
        if self.at == start || total_ms == 0 {
            return Err(format!("expected a duration at '{}'", &self.text[start..]));
        }
        Ok(total_ms)
    }

    fn query(&mut self) -> Result<RangeQuery, String> {
        let name = self.name()?;
        let aggregation = match name.as_str() {
            "sum" => Some(Aggregation::Sum),
            "avg" => Some(Aggregation::Avg),
            "min" => Some(Aggregation::Min),
            "max" => Some(Aggregation::Max),
            "count" => Some(Aggregation::Count),
            _ => None,
        };
        let Some(aggregation) = aggregation else {
            return self.range_function(&name);
        };
        self.skip_space();
        let mut by = Vec::new();
        if !self.text[self.at..].starts_with('(') {
            let keyword = self.name()?;
            if keyword != "by" {
                return Err(format!("{name} {keyword}: only 'by' is supported"));
            }
            self.expect('(')?;
            loop {
                by.push(self.name()?);
                self.skip_space();
                if self.text[self.at..].starts_with(',') {
                    self.at += 1;
                } else {
                    break;
                }
            }
            self.expect(')')?;
        }
        self.expect('(')?;
        let function = self.name()?;
        let mut inner = self.range_function(&function)?;
        self.expect(')')?;
        inner.aggregation = Some((aggregation, by));
        Ok(inner)
    }

    fn range_function(&mut self, name: &str) -> Result<RangeQuery, String> {
        self.expect('(')?;
        let function = match name {
            "sum_over_time" => RangeFunction::SumOverTime,
            "count_over_time" => RangeFunction::CountOverTime,
            "avg_over_time" => RangeFunction::AvgOverTime,
            "min_over_time" => RangeFunction::MinOverTime,
            "max_over_time" => RangeFunction::MaxOverTime,
            "rate" => RangeFunction::Rate,
            "increase" => RangeFunction::Increase,
            "quantile_over_time" => {
                let q = self.number()?;
                if !(0.0..=1.0).contains(&q) {
                    return Err(format!("quantile {q} is outside [0, 1]"));
                }
                self.expect(',')?;
                RangeFunction::QuantileOverTime(q)
            }
            other => return Err(format!("function {other} is not supported")),
        };
        let metric = self.name()?;
        self.expect('[')?;
        let range_ms = self.duration()?;
        self.expect(']')?;
        self.expect(')')?;
        Ok(RangeQuery {
            aggregation: None,
            function,
            metric,
            range_ms,
        })
    }
}

/// `"name"`, quoted for SQL.
fn quoted(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn literal(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// `t` ms as a `timestamptz` expression, e.g. `to_timestamp(1700000100.500)`;
/// `to_timestamp` rounds to the microsecond, so a whole ms is exact.
fn timestamp(t_ms: i64) -> String {
    format!(
        "to_timestamp({}.{:03})",
        t_ms.div_euclid(1000),
        t_ms.rem_euclid(1000)
    )
}

pub fn greatest_common_divisor(a: u64, b: u64) -> u64 {
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    x
}

/// One query as an arm runs it.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryPlan {
    pub id: String,
    pub query: RangeQuery,
    /// The source table, schema-qualified.
    pub source: String,
    /// The continuous aggregate (schema-qualified) and its bucket width.
    pub continuous_aggregate: Option<(String, u64)>,
    pub quantile: QuantileMethod,
    pub asked_from_ms: Option<i64>,
}

impl QueryPlan {
    /// The per-series key columns: the series identity, then the `by` labels.
    fn keys(&self) -> String {
        std::iter::once(SERIES.to_string())
            .chain(self.by().iter().map(|label| quoted(label)))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn by(&self) -> &[String] {
        match &self.query.aggregation {
            Some((_, by)) => by,
            None => &[],
        }
    }

    /// The quantile expression over raw `value`s, e.g.
    /// `percentile_cont(0.99) WITHIN GROUP (ORDER BY value)`.
    fn quantile_over_values(&self, q: f64) -> String {
        match self.quantile {
            QuantileMethod::Exact => format!("percentile_cont({q}) WITHIN GROUP (ORDER BY value)"),
            QuantileMethod::UddSketch => format!("approx_percentile({q}, {UDDSKETCH})"),
            QuantileMethod::TDigest => format!("approx_percentile({q}, {TDIGEST})"),
        }
    }

    /// The continuous aggregate's definition.
    pub fn continuous_aggregate_sql(&self) -> Option<String> {
        let (name, bucket_ms) = self.continuous_aggregate.as_ref()?;
        let columns = match self.query.function {
            RangeFunction::SumOverTime => "sum(value) AS sum_value".to_string(),
            RangeFunction::CountOverTime => "count(*) AS sample_count".to_string(),
            RangeFunction::AvgOverTime => {
                "sum(value) AS sum_value, count(*) AS sample_count".to_string()
            }
            RangeFunction::MinOverTime => "min(value) AS min_value".to_string(),
            RangeFunction::MaxOverTime => "max(value) AS max_value".to_string(),
            RangeFunction::QuantileOverTime(_) => match self.quantile {
                QuantileMethod::Exact => "array_agg(value) AS sample_values".to_string(),
                QuantileMethod::UddSketch => format!("{UDDSKETCH} AS sketch"),
                QuantileMethod::TDigest => format!("{TDIGEST} AS sketch"),
            },
            RangeFunction::Rate | RangeFunction::Increase => {
                "counter_agg(ts, value) AS counter".to_string()
            }
        };
        let keys = self.keys();
        Some(format!(
            "CREATE MATERIALIZED VIEW {name} WITH (timescaledb.continuous, \
             timescaledb.materialized_only = true) AS \
             SELECT time_bucket(INTERVAL '{bucket_ms} milliseconds', ts, \"offset\" => INTERVAL '1 microsecond') AS bucket, \
             {keys}, {columns} FROM {source} GROUP BY bucket, {keys} WITH NO DATA",
            source = self.source
        ))
    }

    /// The SQL of the query at `t_ms`: rows of key columns, then `value`.
    pub fn sql(&self, t_ms: i64) -> String {
        let keys = self.keys();
        let start = timestamp(t_ms - self.query.range_ms as i64);
        let end = timestamp(t_ms);
        let per_series = match &self.continuous_aggregate {
            None => {
                let from = format!("{} WHERE ts > {start} AND ts <= {end}", self.source);
                match self.query.function {
                    RangeFunction::Rate | RangeFunction::Increase => {
                        let counters = format!(
                            "SELECT {keys}, count(*) AS n, min(t_ms) AS first_ms, max(t_ms) AS last_ms, \
                             min(v_first) AS v_first, \
                             max(v_last) - min(v_first) + coalesce(sum(prev) FILTER (WHERE value < prev), 0) \
                             AS increase \
                             FROM (SELECT {keys}, (extract(epoch FROM ts) * 1000)::bigint AS t_ms, value, \
                             lag(value) OVER w AS prev, first_value(value) OVER w AS v_first, \
                             last_value(value) OVER (w ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS v_last \
                             FROM {from} WINDOW w AS (PARTITION BY {SERIES} ORDER BY ts)) AS samples \
                             GROUP BY {keys} HAVING count(*) >= 2"
                        );
                        self.extrapolated(&counters, t_ms)
                    }
                    function => {
                        let expression = match function {
                            RangeFunction::SumOverTime => "sum(value)".to_string(),
                            RangeFunction::CountOverTime => "count(*)::float8".to_string(),
                            RangeFunction::AvgOverTime => "avg(value)".to_string(),
                            RangeFunction::MinOverTime => "min(value)".to_string(),
                            RangeFunction::MaxOverTime => "max(value)".to_string(),
                            RangeFunction::QuantileOverTime(q) => self.quantile_over_values(q),
                            RangeFunction::Rate | RangeFunction::Increase => unreachable!(),
                        };
                        format!("SELECT {keys}, {expression} AS value FROM {from} GROUP BY {keys}")
                    }
                }
            }
            Some((name, _)) => {
                let from = format!("{name} WHERE bucket > {start} AND bucket <= {end}");
                match self.query.function {
                    RangeFunction::Rate | RangeFunction::Increase => {
                        let counters = format!(
                            "SELECT {keys}, num_elements(c) AS n, \
                             (extract(epoch FROM first_time(c)) * 1000)::bigint AS first_ms, \
                             (extract(epoch FROM last_time(c)) * 1000)::bigint AS last_ms, \
                             first_val(c) AS v_first, delta(c) AS increase \
                             FROM (SELECT {keys}, rollup(counter) AS c FROM {from} GROUP BY {keys}) AS rolled \
                             WHERE num_elements(c) >= 2"
                        );
                        self.extrapolated(&counters, t_ms)
                    }
                    RangeFunction::QuantileOverTime(q)
                        if self.quantile == QuantileMethod::Exact =>
                    {
                        format!(
                            "SELECT {keys}, percentile_cont({q}) WITHIN GROUP (ORDER BY v) AS value \
                             FROM {name} CROSS JOIN LATERAL unnest(sample_values) AS v \
                             WHERE bucket > {start} AND bucket <= {end} GROUP BY {keys}"
                        )
                    }
                    function => {
                        let expression = match function {
                            RangeFunction::SumOverTime => "sum(sum_value)".to_string(),
                            RangeFunction::CountOverTime => "sum(sample_count)::float8".to_string(),
                            RangeFunction::AvgOverTime => {
                                "sum(sum_value) / sum(sample_count)".to_string()
                            }
                            RangeFunction::MinOverTime => "min(min_value)".to_string(),
                            RangeFunction::MaxOverTime => "max(max_value)".to_string(),
                            RangeFunction::QuantileOverTime(q) => {
                                format!("approx_percentile({q}, rollup(sketch))")
                            }
                            RangeFunction::Rate | RangeFunction::Increase => unreachable!(),
                        };
                        format!("SELECT {keys}, {expression} AS value FROM {from} GROUP BY {keys}")
                    }
                }
            }
        };
        match &self.query.aggregation {
            None => format!("SELECT {SERIES}, value FROM ({per_series}) AS per_series"),
            Some((aggregation, by)) => {
                let function = match aggregation {
                    Aggregation::Sum => "sum(value)",
                    Aggregation::Avg => "avg(value)",
                    Aggregation::Min => "min(value)",
                    Aggregation::Max => "max(value)",
                    Aggregation::Count => "count(*)::float8",
                };
                let columns: Vec<String> = by.iter().map(|label| quoted(label)).collect();
                let (selected, grouped) = if columns.is_empty() {
                    (String::new(), "()".to_string())
                } else {
                    (format!("{}, ", columns.join(", ")), columns.join(", "))
                };
                format!(
                    "SELECT {selected}{function} AS value FROM ({per_series}) AS per_series \
                     GROUP BY {grouped} HAVING count(*) > 0"
                )
            }
        }
    }

    /// Prometheus `extrapolatedRate` (`promql/functions.go`, v3.15.1) over
    /// `counters`, which gives per series `n`, `first_ms`, `last_ms`,
    /// `v_first` and the reset-corrected `increase` of the window's samples
    /// (at least 2): the 1.1 × average-gap threshold first, then the
    /// zero-point clamp; divided by the range in seconds for a rate.
    fn extrapolated(&self, counters: &str, t_ms: i64) -> String {
        let keys = self.keys();
        let range_ms = self.query.range_ms as i64;
        let per_second = if self.query.function == RangeFunction::Rate {
            format!(" / {}", range_ms as f64 / 1000.0)
        } else {
            String::new()
        };
        let start_ms = t_ms - range_ms;
        format!(
            "SELECT {keys}, increase * (sampled + least(d_start, d_zero) + d_end) / sampled{per_second} AS value \
             FROM (SELECT *, CASE WHEN increase > 0 AND v_first >= 0 THEN sampled * v_first / increase \
             ELSE d_start END AS d_zero \
             FROM (SELECT *, CASE WHEN to_start >= 1.1 * avg_gap THEN avg_gap / 2 ELSE to_start END AS d_start, \
             CASE WHEN to_end >= 1.1 * avg_gap THEN avg_gap / 2 ELSE to_end END AS d_end \
             FROM (SELECT {keys}, increase::float8 AS increase, v_first::float8 AS v_first, \
             (last_ms - first_ms) / 1000.0::float8 AS sampled, \
             (last_ms - first_ms) / 1000.0::float8 / (n - 1) AS avg_gap, \
             (first_ms - ({start_ms})) / 1000.0::float8 AS to_start, \
             ({t_ms} - last_ms) / 1000.0::float8 AS to_end \
             FROM ({counters}) AS counters) AS gaps) AS starts) AS extrapolation"
        )
    }

    /// What the query's answer rows are keyed by.
    fn answer_key(&self) -> AnswerKey {
        match &self.query.aggregation {
            None => AnswerKey::Series,
            Some((_, by)) => AnswerKey::Labels(by.clone()),
        }
    }

    /// The sketch this query answers with instead of the exact quantile.
    fn substitution(&self) -> Option<String> {
        let RangeFunction::QuantileOverTime(_) = self.query.function else {
            return None;
        };
        let sketch = match self.quantile {
            QuantileMethod::Exact => return None,
            QuantileMethod::UddSketch => UDDSKETCH,
            QuantileMethod::TDigest => TDIGEST,
        };
        Some(format!(
            "approx_percentile of {sketch} for quantile_over_time at query {}: approximate",
            self.id
        ))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AnswerKey {
    /// The first column is the series identity.
    Series,
    /// The first columns are these labels.
    Labels(Vec<String>),
}

/// Per metric, the label columns of its source table, e.g. `latency` → `[job]`.
pub type LabelColumns = BTreeMap<String, Vec<String>>;

/// The queries of `workload` as an arm in `mode` runs them in `schema`, and
/// the label columns of each metric's source table. Refuses a query outside
/// the subset in the module docs.
pub fn plan_queries(
    workload: &WorkloadSpec,
    mode: Mode,
    schema: &str,
) -> Result<(Vec<QueryPlan>, LabelColumns), EngineError> {
    let mut plans = Vec::new();
    let mut label_columns = LabelColumns::new();
    for (index, query) in workload.queries.iter().enumerate() {
        let text = query
            .text_in(QueryLanguage::PromQl)
            .ok_or_else(|| EngineError(format!("query {} has no PromQL text", query.id)))?;
        let parsed = parse_query(text)
            .map_err(|error| EngineError(format!("query {} ('{text}'): {error}", query.id)))?;
        if parsed.range_ms != query.window_ms {
            return Err(EngineError(format!(
                "query {} reads [{} ms] but its window is {} ms",
                query.id, parsed.range_ms, query.window_ms
            )));
        }
        let columns = label_columns.entry(parsed.metric.clone()).or_default();
        if let Some((_, by)) = &parsed.aggregation {
            for label in by {
                if SAMPLE_COLUMNS.contains(&label.as_str()) || label == "__name__" {
                    return Err(EngineError(format!(
                        "query {}: grouping by {label} is not supported",
                        query.id
                    )));
                }
                if !columns.contains(label) {
                    columns.push(label.clone());
                }
            }
        }
        let continuous_aggregate = (mode.placement == Placement::ContinuousAggregate).then(|| {
            (
                format!("{schema}.{}", quoted(&format!("q{index}_{}", query.id))),
                greatest_common_divisor(parsed.range_ms, query.evaluation_interval_ms),
            )
        });
        plans.push(QueryPlan {
            id: query.id.clone(),
            source: format!("{schema}.{}", quoted(&parsed.metric)),
            query: parsed,
            continuous_aggregate,
            quantile: mode.quantile,
            asked_from_ms: workload.asked_from_ms(query),
        });
    }
    Ok((plans, label_columns))
}

/// How to reach the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimescaleDbServer {
    /// A libpq connection string, e.g. `host=10.0.0.1 port=5432 dbname=bench`.
    pub connection: String,
    /// Applied with `SET` on every connection, e.g.
    /// `max_parallel_workers_per_gather=0`.
    pub settings: Vec<(String, String)>,
    pub cgroup: Option<CgroupSource>,
}

impl TimescaleDbServer {
    fn connect(&self) -> Result<Client, EngineError> {
        let mut client = Client::connect(&self.connection, NoTls).map_err(|error| {
            EngineError(format!("PostgreSQL at '{}': {error}", self.connection))
        })?;
        for (name, value) in &self.settings {
            client
                .batch_execute(&format!("SET {} = {}", quoted(name), literal(value)))
                .map_err(|error| EngineError(format!("SET {name}: {error}")))?;
        }
        Ok(client)
    }
}

/// A TimescaleDB server; see the module docs.
pub struct TimescaleDbEngine {
    server: TimescaleDbServer,
    description: EngineDescription,
    schema_prefix: String,
}

/// Installs made by this process: numbers each install's schema.
static INSTALL_COUNT: AtomicU64 = AtomicU64::new(0);

fn sql_error(what: &str) -> impl Fn(postgres::Error) -> EngineError + '_ {
    move |error| {
        let detail = error
            .as_db_error()
            .map(|db| db.message().to_string())
            .unwrap_or_else(|| error.to_string());
        EngineError(format!("{what}: {detail}"))
    }
}

impl TimescaleDbEngine {
    /// Connects, checks both extensions and reads the server version. Schemas
    /// of an earlier run (`bench_*`) are refused: dropping them would be
    /// charged to this run.
    pub fn new(server: TimescaleDbServer) -> Result<TimescaleDbEngine, EngineError> {
        let mut client = server.connect()?;
        let extensions: Vec<String> = client
            .query(
                "SELECT extname FROM pg_extension WHERE extname IN ('timescaledb', 'timescaledb_toolkit')",
                &[],
            )
            .map_err(sql_error("reading extensions"))?
            .iter()
            .map(|row| row.get(0))
            .collect();
        for needed in ["timescaledb", "timescaledb_toolkit"] {
            if !extensions.iter().any(|name| name == needed) {
                return Err(EngineError(format!(
                    "the database has no extension {needed}: CREATE EXTENSION {needed}"
                )));
            }
        }
        let leftovers: Vec<String> = client
            .query(
                "SELECT nspname::text FROM pg_namespace WHERE nspname LIKE 'bench\\_%' ORDER BY 1",
                &[],
            )
            .map_err(sql_error("reading schemas"))?
            .iter()
            .map(|row| row.get(0))
            .collect();
        if !leftovers.is_empty() {
            return Err(EngineError(format!(
                "the database holds schemas of an earlier run: {}; start the server from an empty data dir",
                leftovers.join(", ")
            )));
        }
        let version: String = client
            .query_one(
                "SELECT current_setting('server_version') || ' with ' || \
                 (SELECT string_agg(extname || ' ' || extversion, ', ' ORDER BY extname) \
                  FROM pg_extension WHERE extname <> 'plpgsql')",
                &[],
            )
            .map_err(sql_error("reading the version"))?
            .get(0);
        let settings: Vec<String> = server
            .settings
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect();
        Ok(TimescaleDbEngine {
            description: EngineDescription {
                id: "postgresql".into(),
                version: format!("PostgreSQL {version}"),
                version_dirty: false,
                build_profile: if settings.is_empty() {
                    "server settings".into()
                } else {
                    settings.join(" ")
                },
            },
            schema_prefix: format!("bench_{}", std::process::id()),
            server,
        })
    }
}

impl EngineUnderTest for TimescaleDbEngine {
    fn description(&self) -> EngineDescription {
        self.description.clone()
    }

    fn cpu_accounting(&self) -> CpuAccounting {
        match &self.server.cgroup {
            Some(source) => CpuAccounting::Cgroup(source.clone()),
            None => CpuAccounting::NotMeasured,
        }
    }

    fn install(
        &self,
        workload: &WorkloadSpec,
        arm: &ArmSpec,
    ) -> Result<Box<dyn InstalledArm>, EngineError> {
        if arm.engine_options.get("plan_file").is_some() {
            return Err(EngineError(
                "engine postgresql runs each query's PromQL text and installs no plan file: give \
                 it a variant with plans: false (scripts/timescaledb-variants.sh)"
                    .into(),
            ));
        }
        let mode = Mode::of_variant(&arm.name)?;
        let schema = format!(
            "{}_{}",
            self.schema_prefix,
            INSTALL_COUNT.fetch_add(1, Ordering::Relaxed)
        );
        let (queries, label_columns) = plan_queries(workload, mode, &schema)?;
        let mut client = self.server.connect()?;
        let mut statements = vec![format!("CREATE SCHEMA {schema}")];
        let sources: Vec<SourceTable> = label_columns
            .into_iter()
            .map(|(metric, labels)| SourceTable {
                table: format!("{schema}.{}", quoted(&metric)),
                metric,
                labels,
            })
            .collect();
        for source in &sources {
            let labels: String = source
                .labels
                .iter()
                .map(|label| format!(", {} text NOT NULL", quoted(label)))
                .collect();
            statements.push(format!(
                "CREATE TABLE {} (ts timestamptz NOT NULL, value float8 NOT NULL, {SERIES} text NOT NULL{labels})",
                source.table
            ));
            statements.push(format!(
                "SELECT create_hypertable({}, by_range('ts', INTERVAL '1 day'))",
                literal(&source.table)
            ));
        }
        statements.extend(
            queries
                .iter()
                .filter_map(QueryPlan::continuous_aggregate_sql),
        );
        let summary = PlanSummary {
            text: statements
                .iter()
                .map(|statement| format!("{statement};\n"))
                .chain(
                    queries
                        .iter()
                        .map(|query| format!("-- {}\n{};\n", query.id, query.sql(0))),
                )
                .collect(),
            node_kinds: Vec::new(),
            stored_outputs: queries
                .iter()
                .filter_map(|query| query.continuous_aggregate.as_ref())
                .map(|(name, _)| name.clone())
                .collect(),
            substitutions: queries.iter().filter_map(QueryPlan::substitution).collect(),
            sharing_lost: Vec::new(),
        };
        client
            .batch_execute(&statements[0])
            .map_err(sql_error("creating the schema"))?;
        // From here on, dropping the arm drops the schema.
        let mut installed = TimescaleDbArm {
            client: RefCell::new(client),
            schema,
            sources,
            queries,
            // Every sample is after the data start, a multiple of each
            // bucket width; refreshing from -infinity instead would commit
            // once per batch of empty buckets since the epoch.
            refreshed_until_ms: workload.data_start_ms(),
            summary,
        };
        for statement in &statements[1..] {
            installed
                .client
                .get_mut()
                .batch_execute(statement)
                .map_err(sql_error(statement))?;
        }
        Ok(Box::new(installed))
    }
}

/// A metric's hypertable and its label columns.
struct SourceTable {
    metric: String,
    table: String,
    labels: Vec<String>,
}

/// One installed arm: its schema and the queries it answers.
struct TimescaleDbArm {
    /// In a cell: [`InstalledArm::footprint`] reads sizes through `&self`.
    client: RefCell<Client>,
    schema: String,
    sources: Vec<SourceTable>,
    queries: Vec<QueryPlan>,
    /// The end of the last refreshed ingest step (at first, the data start).
    refreshed_until_ms: Option<i64>,
    summary: PlanSummary,
}

impl Drop for TimescaleDbArm {
    fn drop(&mut self) {
        // Best effort: a server that is gone keeps nothing anyway.
        let _ = self
            .client
            .get_mut()
            .batch_execute(&format!("DROP SCHEMA IF EXISTS {} CASCADE", self.schema));
    }
}

/// One source-table row: `ts`, `value`, `series`, then the label columns.
type Row = (SystemTime, f64, String, Vec<String>);

fn system_time(ts_ms: i64) -> SystemTime {
    if ts_ms >= 0 {
        UNIX_EPOCH + Duration::from_millis(ts_ms as u64)
    } else {
        UNIX_EPOCH - Duration::from_millis(ts_ms.unsigned_abs())
    }
}

impl TimescaleDbArm {
    /// `hypertable_size` of a hypertable or a continuous aggregate.
    fn size(&self, relation: &str) -> Result<u64, EngineError> {
        let bytes: Option<i64> = self
            .client
            .borrow_mut()
            .query_one("SELECT hypertable_size($1::text::regclass)", &[&relation])
            .map_err(sql_error(relation))?
            .get(0);
        Ok(bytes.unwrap_or(0).max(0) as u64)
    }
}

impl InstalledArm for TimescaleDbArm {
    fn plan_summary(&self) -> PlanSummary {
        self.summary.clone()
    }

    fn ingest(&mut self, chunk: &SampleChunk) -> Result<StepReport, EngineError> {
        // One pass over the chunk: each sample's row goes to its metric's
        // table; a metric no query reads is skipped.
        let mut rows: Vec<Vec<Row>> = (0..self.sources.len()).map(|_| Vec::new()).collect();
        for sample in &chunk.samples {
            let Some(at) = sample.labels.get("__name__").and_then(|metric| {
                self.sources
                    .iter()
                    .position(|source| &source.metric == metric)
            }) else {
                continue;
            };
            let labels = self.sources[at]
                .labels
                .iter()
                .map(|label| sample.labels.get(label).cloned().unwrap_or_default())
                .collect();
            rows[at].push((
                system_time(sample.ts_ms),
                sample.value,
                serde_json::to_string(sample.labels.as_ref()).expect("a string map serializes"),
                labels,
            ));
        }
        for (source, rows) in self.sources.iter().zip(&rows) {
            if rows.is_empty() {
                continue;
            }
            let columns: String = source
                .labels
                .iter()
                .map(|label| format!(", {}", quoted(label)))
                .collect();
            let mut types = vec![Type::TIMESTAMPTZ, Type::FLOAT8, Type::TEXT];
            types.extend(source.labels.iter().map(|_| Type::TEXT));
            let sink = self
                .client
                .get_mut()
                .copy_in(&format!(
                    "COPY {} (ts, value, {SERIES}{columns}) FROM STDIN (FORMAT binary)",
                    source.table
                ))
                .map_err(sql_error("COPY"))?;
            let mut writer = BinaryCopyInWriter::new(sink, &types);
            for (ts, value, series, labels) in rows {
                let mut row: Vec<&(dyn ToSql + Sync)> = vec![ts, value, series];
                row.extend(labels.iter().map(|label| label as &(dyn ToSql + Sync)));
                writer.write(&row).map_err(sql_error("COPY"))?;
            }
            writer.finish().map_err(sql_error("COPY"))?;
        }
        let start = match self.refreshed_until_ms {
            Some(ms) => format!("{} + INTERVAL '1 microsecond'", timestamp(ms)),
            None => "NULL".into(),
        };
        let end = format!("{} + INTERVAL '1 microsecond'", timestamp(chunk.end_ms));
        for (name, _) in self
            .queries
            .iter()
            .filter_map(|query| query.continuous_aggregate.as_ref())
        {
            // One statement per call: a refresh may not run in a transaction block.
            self.client
                .get_mut()
                .batch_execute(&format!(
                    "CALL refresh_continuous_aggregate({}, {start}, {end})",
                    literal(name)
                ))
                .map_err(sql_error("refreshing a continuous aggregate"))?;
        }
        self.refreshed_until_ms = Some(chunk.end_ms);
        Ok(StepReport::default())
    }

    fn evaluate(&mut self, at_ms: i64) -> Result<(Answers, StepReport), EngineError> {
        let mut answers = BTreeMap::new();
        let mut report = StepReport::default();
        for query in &self.queries {
            if query.asked_from_ms.is_some_and(|from_ms| at_ms < from_ms) {
                continue;
            }
            if let Some((_, bucket_ms)) = &query.continuous_aggregate {
                if at_ms.rem_euclid(*bucket_ms as i64) != 0 {
                    return Err(EngineError(format!(
                        "query {} reads buckets of {bucket_ms} ms, so it answers only at their ends, not at {at_ms} ms",
                        query.id
                    )));
                }
            }
            let started = Instant::now();
            let rows = self
                .client
                .get_mut()
                .query(&query.sql(at_ms), &[])
                .map_err(sql_error(&format!("query {}", query.id)))?;
            report
                .query_wall_ns
                .insert(query.id.clone(), started.elapsed().as_nanos() as u64);
            let mut series = BTreeMap::new();
            let key = query.answer_key();
            for row in rows {
                let value: Option<f64> = row.get(row.len() - 1);
                let value = value
                    .ok_or_else(|| EngineError(format!("query {}: a NULL value", query.id)))?;
                let labels: SeriesLabels = match &key {
                    AnswerKey::Series => {
                        let identity: String = row.get(0);
                        let mut labels: SeriesLabels =
                            serde_json::from_str(&identity).map_err(|error| {
                                EngineError(format!("series identity '{identity}': {error}"))
                            })?;
                        labels.remove("__name__");
                        labels
                    }
                    AnswerKey::Labels(by) => by
                        .iter()
                        .enumerate()
                        .map(|(i, label)| (label.clone(), row.get::<_, String>(i)))
                        .filter(|(_, value)| !value.is_empty())
                        .collect(),
                };
                if series.insert(labels.clone(), value).is_some() {
                    return Err(EngineError(format!(
                        "query {}: two rows for the series {labels:?}",
                        query.id
                    )));
                }
            }
            answers.insert(query.id.clone(), series);
        }
        Ok((Answers(answers), report))
    }

    fn footprint(&self) -> Result<Footprint, EngineError> {
        let mut footprint = Footprint::default();
        for source in &self.sources {
            footprint.raw_retained_bytes += self.size(&source.table)?;
        }
        for view in &self.summary.stored_outputs {
            footprint.view_bytes += self.size(view)?;
        }
        Ok(footprint)
    }
}

#[derive(clap::Args, Debug, Clone)]
pub struct TimescaleDbOptions {
    #[arg(
        long,
        help = "A PostgreSQL connection string for psql, for example \"host=127.0.0.1 port=5432 dbname=bench\"; engine postgresql connects any system that speaks the PostgreSQL protocol this way, which is how TimescaleDB is connected"
    )]
    pub postgresql_connection: Option<String>,
    #[arg(
        long = "postgresql-setting",
        value_parser = super::parse_setting,
        help = "A setting applied with SET before every query, as name=value, for example max_parallel_workers_per_gather=0 (repeatable)"
    )]
    pub postgresql_settings: Vec<(String, String)>,
    #[command(flatten)]
    pub cgroup: ServerCgroupOptions,
}

pub fn periodic_queries(
    matches: &clap::ArgMatches,
    _: &Protocol,
) -> anyhow::Result<Box<dyn EngineUnderTest>> {
    let options = <TimescaleDbOptions as clap::FromArgMatches>::from_arg_matches(matches)?;
    let Some(connection) = options.postgresql_connection else {
        anyhow::bail!("engine postgresql needs --postgresql-connection");
    };
    Ok(Box::new(TimescaleDbEngine::new(TimescaleDbServer {
        connection,
        settings: options.postgresql_settings,
        cgroup: options.cgroup.source(),
    })?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_are_exact_milliseconds() {
        assert_eq!(timestamp(1_700_000_100_500), "to_timestamp(1700000100.500)");
        assert_eq!(timestamp(-1_500), "to_timestamp(-2.500)");
        assert_eq!(timestamp(0), "to_timestamp(0.000)");
    }

    #[test]
    fn identifiers_and_literals_are_escaped() {
        assert_eq!(quoted("a\"b"), "\"a\"\"b\"");
        assert_eq!(literal("it's"), "'it''s'");
    }
}
