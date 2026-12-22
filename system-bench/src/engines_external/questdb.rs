//! QuestDB SQL for the periodic queries of a workload, written the way a
//! QuestDB user writes them, in one of three variants:
//!
//! - [`Variant::Native`]: one table per metric; every query computed at query
//!   time over `ts > T - w AND ts <= T`, exact.
//! - [`Variant::MaterializedViews`]: one hand-written materialized view per
//!   query (`SAMPLE BY b`, `b = gcd(window, evaluation interval)`, refreshed
//!   incrementally after each commit), merged over the window's buckets at
//!   query time. A quantile has no mergeable per-bucket state, so a quantile
//!   query reads the raw table at query time.
//! - [`Variant::Approximate`]: native, with `approx_percentile` for quantiles.
//!
//! Each SQL text holds `{lo}` and `{hi}`, the window's start `T - w` and end
//! `T` in microseconds, replaced at each evaluation.
//!
//! Example: `sum by (job) (sum_over_time(latency[1m]))`, native:
//! `SELECT "job", sum(value) value FROM bench_1_0_latency WHERE ts > {lo} AND ts <= {hi}`.
//!
//! Windows: PromQL's window is `(T - w, T]`. A `SAMPLE BY` bucket is
//! `[s, s + b)`, so an arm with views stores each sample at its time minus
//! 1 µs ([`QuestDbDeployment::timestamp_shift_us`]); with whole-millisecond
//! data, `(T - w, T]` is then exactly the buckets that start in `[T - w, T)`,
//! and that arm's raw reads use `ts >= {lo} AND ts < {hi}`.
//!
//! Rate and increase follow Prometheus `extrapolatedRate` (v3, the formula
//! of the ClickHouse translator): the increase is last − first plus the
//! value before each counter reset (found with `lag`/`lead`), extrapolated
//! to the window's edges.

use std::fmt::Write as _;

use aqpbm_core::harness::engine::{QueryLanguage, WorkloadSpec};

/// How QuestDB computes the queries of an arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Variant {
    Native,
    MaterializedViews,
    Approximate,
}

impl Variant {
    /// The name in a plan file's `questdb_variant`, e.g. `native`.
    pub fn parse(name: &str) -> Option<Variant> {
        match name {
            "native" => Some(Variant::Native),
            "materialized-views" => Some(Variant::MaterializedViews),
            "approximate" => Some(Variant::Approximate),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Variant::Native => "native",
            Variant::MaterializedViews => "materialized-views",
            Variant::Approximate => "approximate",
        }
    }
}

/// `approx_percentile`'s precision: significant decimal digits the
/// HdrHistogram keeps, 2 = values resolved to 1 %, the 1 % relative error
/// the suites' quantile queries ask for.
pub const APPROX_PERCENTILE_PRECISION: u32 = 2;

/// An aggregation over series, `sum by (job) (…)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggregation {
    Sum,
    Min,
    Max,
    Avg,
    Count,
}

impl Aggregation {
    fn parse(name: &str) -> Option<Aggregation> {
        match name {
            "sum" => Some(Aggregation::Sum),
            "min" => Some(Aggregation::Min),
            "max" => Some(Aggregation::Max),
            "avg" => Some(Aggregation::Avg),
            "count" => Some(Aggregation::Count),
            _ => None,
        }
    }

    /// QuestDB's aggregate of a `value` column.
    fn of_values(self) -> &'static str {
        match self {
            Aggregation::Sum => "sum(value)",
            Aggregation::Min => "min(value)",
            Aggregation::Max => "max(value)",
            Aggregation::Avg => "avg(value)",
            Aggregation::Count => "count()",
        }
    }
}

/// A range function of one series.
#[derive(Debug, Clone, PartialEq)]
pub enum RangeFunction {
    /// `<f>_over_time`, f one of sum, min, max, avg, count.
    OverTime(Aggregation),
    /// `quantile_over_time(q, …)`.
    Quantile(f64),
    Rate,
    Increase,
}

/// A query the rules cover: a range function of one metric, optionally
/// aggregated over series.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryShape {
    pub function: RangeFunction,
    pub metric: String,
    pub range_ms: u64,
    /// `sum by (job) (…)`: the aggregation and the labels kept.
    pub outer: Option<(Aggregation, Vec<String>)>,
}

impl QueryShape {
    /// Parses `sum by (job) (rate(requests_total[1m]))` and the like; any
    /// other text is refused with the reason.
    pub fn parse(text: &str) -> Result<QueryShape, String> {
        let mut parser = Parser { text, at: 0 };
        let shape = parser.expression()?;
        parser.skip_space();
        if parser.at != text.len() {
            return Err(format!(
                "no rule for '{text}': unexpected '{}'",
                &text[parser.at..]
            ));
        }
        Ok(shape)
    }
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
}

impl Parser<'_> {
    fn skip_space(&mut self) {
        while self.rest().starts_with(char::is_whitespace) {
            self.at += self.rest().chars().next().map_or(1, char::len_utf8);
        }
    }

    fn rest(&self) -> &str {
        &self.text[self.at..]
    }

    fn refuse(&self, what: &str) -> String {
        format!("no rule for '{}': {what} at '{}'", self.text, self.rest())
    }

    fn expect(&mut self, token: &str) -> Result<(), String> {
        self.skip_space();
        if self.rest().starts_with(token) {
            self.at += token.len();
            Ok(())
        } else {
            Err(self.refuse(&format!("expected '{token}'")))
        }
    }

    /// A PromQL metric or label name.
    fn name(&mut self) -> Result<String, String> {
        self.skip_space();
        let length = self
            .rest()
            .char_indices()
            .find(|&(i, c)| {
                !(c.is_ascii_alphabetic() || c == '_' || c == ':' || (i > 0 && c.is_ascii_digit()))
            })
            .map_or(self.rest().len(), |(i, _)| i);
        if length == 0 {
            return Err(self.refuse("expected a name"));
        }
        let name = self.rest()[..length].to_string();
        self.at += length;
        Ok(name)
    }

    fn number(&mut self) -> Result<f64, String> {
        self.skip_space();
        let length = self
            .rest()
            .find(|c: char| !(c.is_ascii_digit() || c == '.'))
            .unwrap_or(self.rest().len());
        let number = self.rest()[..length]
            .parse()
            .map_err(|_| self.refuse("expected a number"))?;
        self.at += length;
        Ok(number)
    }

    fn expression(&mut self) -> Result<QueryShape, String> {
        let start = self.at;
        let name = self.name()?;
        if let Some(aggregation) = Aggregation::parse(&name) {
            self.skip_space();
            let mut labels = Vec::new();
            if self.rest().starts_with("by") {
                self.expect("by")?;
                self.expect("(")?;
                loop {
                    labels.push(self.name()?);
                    self.skip_space();
                    if self.rest().starts_with(',') {
                        self.at += 1;
                    } else {
                        break;
                    }
                }
                self.expect(")")?;
            } else if self.rest().starts_with("without") {
                return Err(self.refuse("'without'"));
            }
            self.expect("(")?;
            let mut inner = self.expression()?;
            self.expect(")")?;
            if inner.outer.is_some() {
                return Err(self.refuse("an aggregation of an aggregation"));
            }
            inner.outer = Some((aggregation, labels));
            return Ok(inner);
        }
        let function = match name.as_str() {
            "rate" => RangeFunction::Rate,
            "increase" => RangeFunction::Increase,
            "quantile_over_time" => {
                self.expect("(")?;
                let q = self.number()?;
                self.expect(",")?;
                return self.selector_range(RangeFunction::Quantile(q));
            }
            other => match other
                .strip_suffix("_over_time")
                .and_then(Aggregation::parse)
            {
                Some(aggregation) => RangeFunction::OverTime(aggregation),
                None => {
                    self.at = start;
                    return Err(self.refuse("an unknown function"));
                }
            },
        };
        self.expect("(")?;
        self.selector_range(function)
    }

    /// `<metric>[<range>])`, after the function's `(` (and a quantile's `q,`).
    fn selector_range(&mut self, function: RangeFunction) -> Result<QueryShape, String> {
        let metric = self.name()?;
        self.skip_space();
        if self.rest().starts_with('{') {
            return Err(self.refuse("label matchers"));
        }
        self.expect("[")?;
        let end = self
            .rest()
            .find(']')
            .ok_or_else(|| self.refuse("expected ']'"))?;
        let range = self.rest()[..end].trim().to_string();
        let range_ms = duration_ms(&range).ok_or_else(|| self.refuse("a range"))?;
        self.at += end;
        self.expect("]")?;
        self.expect(")")?;
        Ok(QueryShape {
            function,
            metric,
            range_ms,
            outer: None,
        })
    }
}

/// A PromQL duration such as `1m`, `1h30m` or `500ms`, in ms.
fn duration_ms(text: &str) -> Option<u64> {
    let mut total = 0u64;
    let mut rest = text;
    if rest.is_empty() {
        return None;
    }
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit())?;
        if digits == 0 {
            return None;
        }
        let number: u64 = rest[..digits].parse().ok()?;
        rest = &rest[digits..];
        let (unit_ms, length) = if rest.starts_with("ms") {
            (1, 2)
        } else {
            let unit = match rest.chars().next()? {
                's' => 1_000,
                'm' => 60_000,
                'h' => 3_600_000,
                'd' => 86_400_000,
                'w' => 604_800_000,
                'y' => 31_536_000_000,
                _ => return None,
            };
            (unit, 1)
        };
        total = total.checked_add(number.checked_mul(unit_ms)?)?;
        rest = &rest[length..];
    }
    Some(total)
}

/// A metric's table: where its samples are written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceTable {
    pub metric: String,
    pub table: String,
    /// One `SYMBOL` column per label, in the data record's order.
    pub label_columns: Vec<String>,
}

/// A workload query as the arm runs it.
#[derive(Debug, Clone, PartialEq)]
pub struct QuestDbQuery {
    pub id: String,
    /// SQL with `{lo}` and `{hi}` (µs).
    pub sql: String,
    pub window_ms: u64,
    /// Evaluation times must be multiples of this (a view's bucket); 1 for
    /// a query over the raw table.
    pub step_ms: u64,
    pub rule: String,
}

/// A materialized view and the table it reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MaterializedView {
    pub name: String,
    pub base_table: String,
}

/// What an arm installs on QuestDB.
#[derive(Debug, Clone, PartialEq)]
pub struct QuestDbDeployment {
    pub variant: Variant,
    pub sources: Vec<SourceTable>,
    /// `CREATE TABLE` then `CREATE MATERIALIZED VIEW` statements, in order.
    pub statements: Vec<String>,
    pub views: Vec<MaterializedView>,
    pub queries: Vec<QuestDbQuery>,
    /// Each sample is stored at its time minus this many µs (1 with views,
    /// see the module docs).
    pub timestamp_shift_us: i64,
    /// Rules whose answers differ from PromQL's, e.g. an approximate quantile.
    pub substitutions: Vec<String>,
}

impl QuestDbDeployment {
    /// Every statement and query, for the arm's plan text.
    pub fn script(&self) -> String {
        let mut text = format!("-- QuestDB variant {}\n", self.variant.name());
        for statement in &self.statements {
            let _ = writeln!(text, "{statement};");
        }
        for query in &self.queries {
            let _ = writeln!(text, "-- {} ({})\n{};", query.id, query.rule, query.sql);
        }
        text
    }
}

/// A QuestDB identifier in double quotes.
pub fn quoted(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn table_name(prefix: &str, metric: &str) -> String {
    let name: String = metric
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    format!("{prefix}_{name}")
}

fn greatest_common_divisor(a: u64, b: u64) -> u64 {
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    x
}

/// `10000` ms as QuestDB's `10s`, or `T` (ms) when not whole seconds.
fn sample_by(bucket_ms: u64) -> String {
    if bucket_ms.is_multiple_of(1000) {
        format!("{}s", bucket_ms / 1000)
    } else {
        format!("{bucket_ms}T")
    }
}

/// The SQL of every query of `workload` in `variant`, with tables named
/// `<prefix>_<metric>` and views `<prefix>_<query id>`. Refused: a query
/// with no PromQL text the rules cover, a metric without a data record (its
/// labels are unknown), a label named `ts` or `value`, and, with views, a
/// bucket that does not divide the data start.
pub fn deploy(
    workload: &WorkloadSpec,
    variant: Variant,
    prefix: &str,
) -> Result<QuestDbDeployment, String> {
    let shift: i64 = i64::from(variant == Variant::MaterializedViews);
    let mut deployment = QuestDbDeployment {
        variant,
        sources: Vec::new(),
        statements: Vec::new(),
        views: Vec::new(),
        queries: Vec::new(),
        timestamp_shift_us: shift,
        substitutions: Vec::new(),
    };
    let mut shapes = Vec::new();
    for query in &workload.queries {
        let mut reasons = Vec::new();
        let shape = query
            .texts
            .iter()
            .filter(|text| text.language == QueryLanguage::PromQl)
            .find_map(|text| {
                QueryShape::parse(&text.text)
                    .map_err(|reason| reasons.push(reason))
                    .ok()
            })
            .ok_or_else(|| {
                if reasons.is_empty() {
                    format!("query {} has no PromQL text", query.id)
                } else {
                    format!("query {}: {}", query.id, reasons.join("; "))
                }
            })?;
        if shape.range_ms != query.window_ms {
            return Err(format!(
                "query {}: range {} ms differs from the workload window {} ms",
                query.id, shape.range_ms, query.window_ms
            ));
        }
        if !deployment.sources.iter().any(|s| s.metric == shape.metric) {
            let record = workload
                .data
                .iter()
                .find(|record| record.metric == shape.metric)
                .ok_or_else(|| {
                    format!(
                        "query {}: metric {} has no data record, so its labels are unknown",
                        query.id, shape.metric
                    )
                })?;
            let label_columns: Vec<String> = record
                .description
                .labels
                .iter()
                .map(|label| label.name.clone())
                .filter(|name| name != "__name__")
                .collect();
            if let Some(clash) = label_columns.iter().find(|l| *l == "ts" || *l == "value") {
                return Err(format!(
                    "metric {} has a label named {clash}, the name of a sample column",
                    shape.metric
                ));
            }
            deployment.sources.push(SourceTable {
                metric: shape.metric.clone(),
                table: table_name(prefix, &shape.metric),
                label_columns,
            });
        }
        if let Some((_, by)) = &shape.outer {
            let source = deployment.sources.iter().find(|s| s.metric == shape.metric);
            if let Some(missing) = by
                .iter()
                .find(|l| !source.is_some_and(|s| s.label_columns.contains(l)))
            {
                return Err(format!(
                    "query {}: label {missing} is not a label of {}",
                    query.id, shape.metric
                ));
            }
        }
        shapes.push(shape);
    }
    for source in &deployment.sources {
        let mut columns: Vec<String> = source
            .label_columns
            .iter()
            .map(|label| format!("{} SYMBOL", quoted(label)))
            .collect();
        columns.push("value DOUBLE".into());
        columns.push("ts TIMESTAMP".into());
        deployment.statements.push(format!(
            "CREATE TABLE {} ({}) TIMESTAMP(ts) PARTITION BY DAY WAL",
            source.table,
            columns.join(", ")
        ));
    }
    let data_start_ms = workload.data_start_ms().unwrap_or(0);
    for (query, shape) in workload.queries.iter().zip(&shapes) {
        let source = deployment
            .sources
            .iter()
            .find(|s| s.metric == shape.metric)
            .expect("added above")
            .clone();
        let rule = Rule {
            shape,
            source: &source,
            variant,
        };
        let (sql, step_ms, rule_text) = if variant == Variant::MaterializedViews && rule.has_view()
        {
            let bucket_ms = greatest_common_divisor(query.window_ms, query.evaluation_interval_ms);
            if data_start_ms.rem_euclid(bucket_ms as i64) != 0 {
                return Err(format!(
                    "query {}: the view's buckets of {bucket_ms} ms do not divide the data start ({data_start_ms} ms)",
                    query.id
                ));
            }
            let view = format!("{prefix}_{}", query.id);
            let (create, sql) = rule.view(&view, bucket_ms);
            deployment.statements.push(create);
            deployment.views.push(MaterializedView {
                name: view,
                base_table: source.table.clone(),
            });
            if matches!(
                shape.function,
                RangeFunction::Rate | RangeFunction::Increase
            ) {
                deployment.substitutions.push(format!(
                    "query {}: rate over materialized-view buckets of {bucket_ms} ms misses a counter reset inside one bucket",
                    query.id
                ));
            }
            (
                sql,
                bucket_ms,
                format!("materialized view SAMPLE BY {}", sample_by(bucket_ms)),
            )
        } else {
            if let (Variant::Approximate, RangeFunction::Quantile(q)) = (variant, &shape.function) {
                deployment.substitutions.push(format!(
                    "query {}: approx_percentile(value, {q}, {APPROX_PERCENTILE_PRECISION}) for quantile_over_time",
                    query.id
                ));
            }
            let text = match (variant, &shape.function) {
                (Variant::MaterializedViews, RangeFunction::Quantile(_)) => {
                    "raw table at query time (no mergeable quantile state)"
                }
                _ => "raw table at query time",
            };
            (rule.raw(shift), 1, text.to_string())
        };
        deployment.queries.push(QuestDbQuery {
            id: query.id.clone(),
            sql,
            window_ms: query.window_ms,
            step_ms,
            rule: rule_text,
        });
    }
    Ok(deployment)
}

/// The SQL of one query.
struct Rule<'a> {
    shape: &'a QueryShape,
    source: &'a SourceTable,
    variant: Variant,
}

impl Rule<'_> {
    fn labels(&self) -> String {
        column_list(&self.source.label_columns)
    }

    /// The labels the answer keeps without an aggregation over series
    /// (direct grouping), e.g. `sum by (job) (sum_over_time(…))` groups by
    /// `job` right away: a sum of per-series sums is the sum of the samples.
    fn direct_group(&self) -> Option<&[String]> {
        let (outer, by) = self.shape.outer.as_ref()?;
        let RangeFunction::OverTime(inner) = self.shape.function else {
            return None;
        };
        matches!(
            (outer, inner),
            (Aggregation::Sum, Aggregation::Sum)
                | (Aggregation::Sum, Aggregation::Count)
                | (Aggregation::Max, Aggregation::Max)
                | (Aggregation::Min, Aggregation::Min)
        )
        .then_some(by.as_slice())
    }

    fn has_view(&self) -> bool {
        !matches!(self.shape.function, RangeFunction::Quantile(_))
    }

    /// `labels` then `rest`, comma-separated, with no leading comma when
    /// there are no labels.
    fn select(labels: &[String], rest: &str) -> String {
        if labels.is_empty() {
            rest.to_string()
        } else {
            format!("{}, {rest}", column_list(labels))
        }
    }

    /// `sum by (job) (…)` over a per-series relation `inner`.
    fn outer(&self, inner: String) -> String {
        match &self.shape.outer {
            Some((aggregation, by)) => format!(
                "SELECT {} FROM ({inner})",
                Self::select(by, &format!("{} value", aggregation.of_values()))
            ),
            None => inner,
        }
    }

    /// The query over the raw table; samples stored `shift` µs early.
    fn raw(&self, shift: i64) -> String {
        let table = &self.source.table;
        let window = if shift == 0 {
            "ts > {lo} AND ts <= {hi}"
        } else {
            "ts >= {lo} AND ts < {hi}"
        };
        if let Some(by) = self.direct_group() {
            let RangeFunction::OverTime(inner) = self.shape.function else {
                unreachable!("direct grouping is of an _over_time");
            };
            return format!(
                "SELECT {} FROM {table} WHERE {window}",
                Self::select(by, &format!("{} value", inner.of_values()))
            );
        }
        let labels = &self.source.label_columns;
        let per_series = match &self.shape.function {
            RangeFunction::OverTime(f) => format!(
                "SELECT {} FROM {table} WHERE {window}",
                Self::select(labels, &format!("{} value", f.of_values()))
            ),
            RangeFunction::Quantile(q) => {
                let function = match self.variant {
                    Variant::Approximate => {
                        format!("approx_percentile(value, {q}, {APPROX_PERCENTILE_PRECISION})")
                    }
                    _ => format!("percentile_cont(value, {q})"),
                };
                format!(
                    "SELECT {} FROM {table} WHERE {window}",
                    Self::select(labels, &format!("{function} value"))
                )
            }
            RangeFunction::Rate | RangeFunction::Increase => {
                let partition = self.partition();
                let counter = format!(
                    "SELECT {}, count() n, cast(min(ts) AS LONG) + {shift} first_us, \
                     cast(max(ts) AS LONG) + {shift} last_us, \
                     max(CASE WHEN prev IS NULL THEN value END) v_first, \
                     max(CASE WHEN nxt IS NULL THEN value END) - max(CASE WHEN prev IS NULL THEN value END) \
                     + sum(CASE WHEN value < prev THEN prev ELSE 0.0 END) increase \
                     FROM (SELECT {}, ts, value, \
                     lag(value) OVER ({partition}) prev, lead(value) OVER ({partition}) nxt \
                     FROM {table} WHERE {window})",
                    self.labels(),
                    self.labels(),
                );
                self.extrapolated(counter)
            }
        };
        self.outer(per_series)
    }

    fn partition(&self) -> String {
        if self.source.label_columns.is_empty() {
            "ORDER BY ts".into()
        } else {
            format!("PARTITION BY {} ORDER BY ts", self.labels())
        }
    }

    /// Prometheus `extrapolatedRate` over per-series rows of `n`,
    /// `first_us`, `last_us`, `v_first` and `increase`.
    fn extrapolated(&self, counter: String) -> String {
        let labels = &self.source.label_columns;
        let per_second = if self.shape.function == RangeFunction::Rate {
            format!(" / {}", self.shape.range_ms as f64 / 1000.0)
        } else {
            String::new()
        };
        format!(
            "SELECT {} FROM (\
             SELECT {}, CASE WHEN increase > 0 AND v_first >= 0 THEN sampled * v_first / increase ELSE d_start END d_zero FROM (\
             SELECT {}, CASE WHEN raw_start >= 1.1 * gap THEN gap / 2 ELSE raw_start END d_start, \
             CASE WHEN raw_end >= 1.1 * gap THEN gap / 2 ELSE raw_end END d_end FROM (\
             SELECT {}, (last_us - first_us) / 1000000.0 sampled, \
             (last_us - first_us) / 1000000.0 / (n - 1) gap, \
             (first_us - {{lo}}) / 1000000.0 raw_start, ({{hi}} - last_us) / 1000000.0 raw_end \
             FROM ({counter}) WHERE n >= 2)))",
            Self::select(
                labels,
                &format!("increase * (sampled + least(d_start, d_zero) + d_end) / sampled{per_second} value")
            ),
            Self::select(labels, "increase, sampled, d_start, d_end"),
            Self::select(labels, "increase, v_first, sampled, raw_start, raw_end"),
            Self::select(labels, "n, increase, v_first"),
        )
    }

    /// The `CREATE MATERIALIZED VIEW` of this query and the query over it.
    fn view(&self, view: &str, bucket_ms: u64) -> (String, String) {
        let table = &self.source.table;
        let window = "ts >= {lo} AND ts < {hi}";
        let every = sample_by(bucket_ms);
        let (group, state, merged): (&[String], &str, &str) = match (&self.shape.function, self.direct_group()) {
            (RangeFunction::OverTime(f), direct) => {
                let group = direct.unwrap_or(&self.source.label_columns);
                let (state, merged) = match f {
                    Aggregation::Sum => ("sum(value) s", "sum(s)"),
                    Aggregation::Count => ("count() c", "sum(c)"),
                    Aggregation::Min => ("min(value) m", "min(m)"),
                    Aggregation::Max => ("max(value) m", "max(m)"),
                    Aggregation::Avg => ("sum(value) s, count() c", "sum(s) / sum(c)"),
                };
                (group, state, merged)
            }
            (RangeFunction::Rate | RangeFunction::Increase, _) => (
                &self.source.label_columns,
                "count() n, min(ts) first_ts, max(ts) last_ts, first(value) v_first, last(value) v_last",
                "",
            ),
            (RangeFunction::Quantile(_), _) => unreachable!("no view for a quantile"),
        };
        let create = format!(
            "CREATE MATERIALIZED VIEW {view} REFRESH IMMEDIATE AS (SELECT ts, {} FROM {table} SAMPLE BY {every})",
            Self::select(group, state)
        );
        let query = if merged.is_empty() {
            let partition = self.partition();
            let counter = format!(
                "SELECT {}, sum(n) n, cast(min(first_ts) AS LONG) + 1 first_us, \
                 cast(max(last_ts) AS LONG) + 1 last_us, \
                 max(CASE WHEN prev IS NULL THEN v_first END) v_first, \
                 max(CASE WHEN nxt IS NULL THEN v_last END) - max(CASE WHEN prev IS NULL THEN v_first END) \
                 + sum(CASE WHEN v_first < prev THEN prev ELSE 0.0 END) increase \
                 FROM (SELECT {}, ts, n, first_ts, last_ts, v_first, v_last, \
                 lag(v_last) OVER ({partition}) prev, lead(v_first) OVER ({partition}) nxt \
                 FROM {view} WHERE {window})",
                self.labels(),
                self.labels(),
            );
            self.outer(self.extrapolated(counter))
        } else {
            let per_group = format!(
                "SELECT {} FROM {view} WHERE {window}",
                Self::select(group, &format!("{merged} value"))
            );
            if self.direct_group().is_some() {
                per_group
            } else {
                self.outer(per_group)
            }
        };
        (create, query)
    }
}

fn column_list(labels: &[String]) -> String {
    labels
        .iter()
        .map(|l| quoted(l))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(duration_ms("1m"), Some(60_000));
        assert_eq!(duration_ms("1h30m"), Some(5_400_000));
        assert_eq!(duration_ms("500ms"), Some(500));
        assert_eq!(duration_ms("m"), None);
        assert_eq!(duration_ms(""), None);
    }

    fn shape(text: &str) -> QueryShape {
        QueryShape::parse(text).unwrap_or_else(|e| panic!("{e}"))
    }

    #[test]
    fn every_showcase_text_parses() {
        let job = Some((Aggregation::Avg, vec!["job".to_string()]));
        assert_eq!(
            shape("avg by (job) (quantile_over_time(0.9, latency[1h]))"),
            QueryShape {
                function: RangeFunction::Quantile(0.9),
                metric: "latency".into(),
                range_ms: 3_600_000,
                outer: job,
            }
        );
        assert_eq!(
            shape("quantile_over_time(0.99, latency[1m])").function,
            RangeFunction::Quantile(0.99)
        );
        assert_eq!(
            shape("max_over_time(latency[1m])").function,
            RangeFunction::OverTime(Aggregation::Max)
        );
        let rate = shape("sum by (job) (rate(requests_total[1m]))");
        assert_eq!(rate.function, RangeFunction::Rate);
        assert_eq!(rate.metric, "requests_total");
        assert_eq!(rate.outer, Some((Aggregation::Sum, vec!["job".into()])));
        assert_eq!(
            shape("sum by (job) (count_over_time(latency[1m]))").function,
            RangeFunction::OverTime(Aggregation::Count)
        );
        assert_eq!(
            shape("sum by(job, instance)(sum_over_time(latency[5m]))").outer,
            Some((Aggregation::Sum, vec!["job".into(), "instance".into()]))
        );
        assert_eq!(shape("increase(x[30s])").function, RangeFunction::Increase);
    }

    #[test]
    fn other_texts_are_refused_with_the_reason() {
        for (text, reason) in [
            ("latency", "unknown function"),
            ("rate(latency{job=\"a\"}[1m])", "label matchers"),
            ("sum without (job) (rate(x[1m]))", "'without'"),
            ("irate(x[1m])", "unknown function"),
            ("sum(sum(rate(x[1m])))", "aggregation of an aggregation"),
            ("rate(x[1m]) * 2", "unexpected"),
        ] {
            let error = QueryShape::parse(text).unwrap_err();
            assert!(error.contains(reason), "{text}: {error}");
        }
    }

    fn workload(texts: &[&str], interval_ms: u64, start_ms: i64) -> WorkloadSpec {
        use aqpbm_core::harness::engine::{QueryText, WorkloadQuery};
        let record = |metric: &str| -> aqpbm_core::harness::data::DataRecord {
            serde_json::from_value(serde_json::json!({
                "metric": metric,
                "description": {
                    "labels": [{"name": "job", "cardinality": 2}, {"name": "instance", "cardinality": 2}],
                    "series_num": 4, "start_ms": start_ms, "sample_interval_ms": 1000,
                    "duration_ms": 600000,
                    "value_distribution": {"kind": "uniform", "lower_bound": 0.0, "upper_bound": 1.0, "seed": 0},
                    "counter": metric.ends_with("_total"), "seed": 1
                }
            }))
            .unwrap()
        };
        WorkloadSpec::periodic(
            "w".into(),
            texts
                .iter()
                .enumerate()
                .map(|(i, text)| WorkloadQuery {
                    id: format!("q{}", i + 1),
                    texts: vec![QueryText {
                        language: QueryLanguage::PromQl,
                        text: text.to_string(),
                        dialect: None,
                    }],
                    window_ms: QueryShape::parse(text).unwrap().range_ms,
                    evaluation_interval_ms: interval_ms,
                    truth: None,
                    threshold: None,
                    unit: None,
                    accuracy_metric: None,
                })
                .collect(),
            vec![record("latency"), record("requests_total")],
        )
    }

    const JOINT: &[&str] = &[
        "quantile_over_time(0.99, latency[1m])",
        "avg by (job) (quantile_over_time(0.9, latency[1m]))",
        "max_over_time(latency[1m])",
        "sum by (job) (rate(requests_total[1m]))",
        "sum by (job) (sum_over_time(latency[1m]))",
        "sum by (job) (count_over_time(latency[1m]))",
    ];

    #[test]
    fn native_reads_the_left_open_window_at_query_time() {
        let d = deploy(&workload(JOINT, 10_000, 0), Variant::Native, "p").unwrap();
        assert_eq!(d.timestamp_shift_us, 0);
        assert!(d.views.is_empty() && d.substitutions.is_empty());
        assert_eq!(
            d.statements,
            vec![
                "CREATE TABLE p_latency (\"job\" SYMBOL, \"instance\" SYMBOL, value DOUBLE, ts TIMESTAMP) TIMESTAMP(ts) PARTITION BY DAY WAL",
                "CREATE TABLE p_requests_total (\"job\" SYMBOL, \"instance\" SYMBOL, value DOUBLE, ts TIMESTAMP) TIMESTAMP(ts) PARTITION BY DAY WAL",
            ]
        );
        let sql: Vec<&str> = d.queries.iter().map(|q| q.sql.as_str()).collect();
        assert_eq!(
            sql[0],
            "SELECT \"job\", \"instance\", percentile_cont(value, 0.99) value FROM p_latency WHERE ts > {lo} AND ts <= {hi}"
        );
        assert_eq!(
            sql[1],
            "SELECT \"job\", avg(value) value FROM (SELECT \"job\", \"instance\", percentile_cont(value, 0.9) value FROM p_latency WHERE ts > {lo} AND ts <= {hi})"
        );
        assert_eq!(
            sql[4],
            "SELECT \"job\", sum(value) value FROM p_latency WHERE ts > {lo} AND ts <= {hi}"
        );
        assert_eq!(
            sql[5],
            "SELECT \"job\", count() value FROM p_latency WHERE ts > {lo} AND ts <= {hi}"
        );
        assert!(sql[3]
            .contains("lag(value) OVER (PARTITION BY \"job\", \"instance\" ORDER BY ts) prev"));
        assert!(sql[3].contains("/ 60 value"), "{}", sql[3]);
        assert!(sql[3].contains("WHERE n >= 2"));
        assert!(d.queries.iter().all(|q| q.step_ms == 1));
    }

    #[test]
    fn approximate_differs_from_native_only_in_quantiles() {
        let native = deploy(&workload(JOINT, 10_000, 0), Variant::Native, "p").unwrap();
        let approx = deploy(&workload(JOINT, 10_000, 0), Variant::Approximate, "p").unwrap();
        for (n, a) in native.queries.iter().zip(&approx.queries) {
            assert_eq!(
                n.sql
                    .replace(
                        "percentile_cont(value, 0.99)",
                        "approx_percentile(value, 0.99, 2)"
                    )
                    .replace(
                        "percentile_cont(value, 0.9)",
                        "approx_percentile(value, 0.9, 2)"
                    ),
                a.sql
            );
        }
        assert_eq!(approx.substitutions.len(), 2);
    }

    #[test]
    fn views_are_per_query_except_quantiles() {
        let d = deploy(&workload(JOINT, 10_000, 0), Variant::MaterializedViews, "p").unwrap();
        assert_eq!(d.timestamp_shift_us, 1);
        let names: Vec<&str> = d.views.iter().map(|v| v.name.as_str()).collect();
        assert_eq!(names, vec!["p_q3", "p_q4", "p_q5", "p_q6"]);
        let steps: Vec<u64> = d.queries.iter().map(|q| q.step_ms).collect();
        assert_eq!(steps, vec![1, 1, 10_000, 10_000, 10_000, 10_000]);
        assert_eq!(
            d.queries[0].sql,
            "SELECT \"job\", \"instance\", percentile_cont(value, 0.99) value FROM p_latency WHERE ts >= {lo} AND ts < {hi}"
        );
        assert_eq!(
            d.statements[2],
            "CREATE MATERIALIZED VIEW p_q3 REFRESH IMMEDIATE AS (SELECT ts, \"job\", \"instance\", max(value) m FROM p_latency SAMPLE BY 10s)"
        );
        assert_eq!(
            d.queries[2].sql,
            "SELECT \"job\", \"instance\", max(m) value FROM p_q3 WHERE ts >= {lo} AND ts < {hi}"
        );
        // sum of sums: grouped by job in the view itself.
        assert_eq!(
            d.statements[4],
            "CREATE MATERIALIZED VIEW p_q5 REFRESH IMMEDIATE AS (SELECT ts, \"job\", sum(value) s FROM p_latency SAMPLE BY 10s)"
        );
        assert_eq!(
            d.queries[5].sql,
            "SELECT \"job\", sum(c) value FROM p_q6 WHERE ts >= {lo} AND ts < {hi}"
        );
        assert!(d.statements[3].contains("first(value) v_first, last(value) v_last"));
        assert!(d.queries[3]
            .sql
            .contains("cast(min(first_ts) AS LONG) + 1 first_us"));
        assert_eq!(d.substitutions.len(), 1, "{:?}", d.substitutions);
        assert!(d.substitutions[0].contains("reset inside one bucket"));
    }

    #[test]
    fn view_buckets_are_the_gcd_and_must_divide_the_data_start() {
        let hour = &["max_over_time(latency[1h])"];
        let d = deploy(
            &workload(hour, 60_000, 1_700_000_040_000),
            Variant::MaterializedViews,
            "p",
        )
        .unwrap();
        assert!(
            d.statements[1].ends_with("SAMPLE BY 60s)"),
            "{}",
            d.statements[1]
        );
        let error = deploy(
            &workload(hour, 60_000, 1_700_000_001_000),
            Variant::MaterializedViews,
            "p",
        )
        .unwrap_err();
        assert!(error.contains("do not divide the data start"), "{error}");
        // Native reads raw rows and takes any start.
        deploy(
            &workload(hour, 60_000, 1_700_000_001_000),
            Variant::Native,
            "p",
        )
        .unwrap();
    }

    #[test]
    fn unknown_metrics_and_sample_column_labels_are_refused() {
        let error = deploy(
            &workload(&["max_over_time(other[1m])"], 10_000, 0),
            Variant::Native,
            "p",
        )
        .unwrap_err();
        assert!(error.contains("no data record"), "{error}");
        let mut w = workload(&["max_over_time(latency[1m])"], 10_000, 0);
        w.data[0].description.labels[0].name = "ts".into();
        let error = deploy(&w, Variant::Native, "p").unwrap_err();
        assert!(error.contains("label named ts"), "{error}");
        let error = deploy(
            &workload(&["sum by (zone) (max_over_time(latency[1m]))"], 10_000, 0),
            Variant::Native,
            "p",
        )
        .unwrap_err();
        assert!(error.contains("label zone"), "{error}");
    }
}
