//! The PromQL shapes the InfluxDB 3 adapter runs, and the InfluxDB SQL of
//! each shape in each way of running it ([`Mode`]).
//!
//! A query is `[AGG [by (l, …)]] (RANGE(m[w]))`, `RANGE` one of
//! `sum/count/min/max/avg_over_time`, `quantile_over_time(φ, …)`, `rate` and
//! `increase`, `AGG` one of `sum/count/min/max/avg`. Anything else is refused.
//!
//! Data model: one table per metric, one tag column per label, one float
//! field `value`, and `time`. A query at `T` reads `(T − w, T]`:
//! `time > to_timestamp_millis(T − w) AND time <= to_timestamp_millis(T)`.
//!
//! Example: `sum by (job) (rate(requests_total[1m]))` at `T` =
//! 1,700,000,100,000 ms over tags `instance` and `job` is, natively,
//! Prometheus `extrapolatedRate` per (`instance`, `job`) series over the raw
//! rows, summed per `job`.

use std::fmt::Write as _;

/// How an arm runs its queries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Every query computed at query time from the raw rows, exactly.
    Native,
    /// Queries with an exact downsample read a table a processing-engine
    /// plugin fills at ingest; the others run as in [`Mode::Native`].
    Downsampled,
    /// Quantiles with `approx_percentile_cont` at query time; the others run
    /// as in [`Mode::Native`].
    Approximate,
}

impl Mode {
    /// The mode a run-directory variant names, e.g. `influxdb3.native`.
    pub fn of_variant(name: &str) -> Option<Mode> {
        match name {
            "influxdb3.native" => Some(Mode::Native),
            "influxdb3.downsampled" => Some(Mode::Downsampled),
            "influxdb3.approximate" => Some(Mode::Approximate),
            _ => None,
        }
    }
}

/// A function over a range of one series.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RangeFunction {
    Sum,
    Count,
    Min,
    Max,
    Avg,
    Quantile(f64),
    Rate,
    Increase,
}

/// An aggregation across series.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Aggregation {
    Sum,
    Count,
    Min,
    Max,
    Avg,
}

/// One accepted query.
#[derive(Debug, Clone, PartialEq)]
pub struct QueryShape {
    /// The aggregation across series and its `by` labels (empty: one group).
    pub outer: Option<(Aggregation, Vec<String>)>,
    pub function: RangeFunction,
    pub metric: String,
    pub range_ms: u64,
}

/// Parses `text`; the error says what is not accepted.
pub fn parse(text: &str) -> Result<QueryShape, String> {
    let tokens = tokenize(text)?;
    let mut parser = Parser { tokens, at: 0 };
    let shape = parser.query()?;
    if parser.at != parser.tokens.len() {
        return Err(format!("'{text}': unexpected text after the query"));
    }
    Ok(shape)
}

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Word(String),
    Number(f64),
    Duration(u64),
    Open,
    Close,
    OpenBracket,
    CloseBracket,
    Comma,
}

fn tokenize(text: &str) -> Result<Vec<Token>, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut in_brackets = false;
    while i < chars.len() {
        let c = chars[i];
        match c {
            ' ' | '\t' | '\n' => i += 1,
            '(' => {
                tokens.push(Token::Open);
                i += 1
            }
            ')' => {
                tokens.push(Token::Close);
                i += 1
            }
            '[' => {
                tokens.push(Token::OpenBracket);
                in_brackets = true;
                i += 1
            }
            ']' => {
                tokens.push(Token::CloseBracket);
                in_brackets = false;
                i += 1
            }
            ',' => {
                tokens.push(Token::Comma);
                i += 1
            }
            _ if in_brackets => {
                let start = i;
                while i < chars.len() && chars[i] != ']' {
                    i += 1;
                }
                let duration: String = chars[start..i].iter().collect();
                tokens.push(Token::Duration(parse_duration(duration.trim())?));
            }
            c if c.is_ascii_digit() || c == '.' => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_ascii_digit() || matches!(chars[i], '.' | 'e' | 'E'))
                {
                    i += 1;
                }
                let number: String = chars[start..i].iter().collect();
                tokens.push(Token::Number(
                    number
                        .parse()
                        .map_err(|_| format!("'{number}' is not a number"))?,
                ));
            }
            c if c.is_ascii_alphabetic() || c == '_' || c == ':' => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric() || matches!(chars[i], '_' | ':'))
                {
                    i += 1;
                }
                tokens.push(Token::Word(chars[start..i].iter().collect()));
            }
            other => return Err(format!("'{text}': '{other}' is not accepted")),
        }
    }
    Ok(tokens)
}

/// A PromQL duration such as `1m`, `90s`, `1h30m` or `500ms`, in ms.
fn parse_duration(text: &str) -> Result<u64, String> {
    let mut total = 0u64;
    let mut rest = text;
    if rest.is_empty() {
        return Err("an empty range".into());
    }
    while !rest.is_empty() {
        let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits == 0 {
            return Err(format!("range '{text}' is not a duration"));
        }
        let number: u64 = rest[..digits]
            .parse()
            .map_err(|_| format!("range '{text}' is not a duration"))?;
        rest = &rest[digits..];
        let unit = rest.chars().take_while(|c| c.is_ascii_alphabetic()).count();
        let factor = match &rest[..unit] {
            "ms" => 1,
            "s" => 1_000,
            "m" => 60_000,
            "h" => 3_600_000,
            "d" => 86_400_000,
            "w" => 604_800_000,
            "y" => 31_536_000_000,
            other => return Err(format!("range '{text}': unit '{other}'")),
        };
        rest = &rest[unit..];
        total += number * factor;
    }
    Ok(total)
}

struct Parser {
    tokens: Vec<Token>,
    at: usize,
}

impl Parser {
    fn next(&mut self) -> Option<Token> {
        let token = self.tokens.get(self.at).cloned();
        self.at += 1;
        token
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.at)
    }

    fn expect(&mut self, wanted: Token) -> Result<(), String> {
        match self.next() {
            Some(token) if token == wanted => Ok(()),
            other => Err(format!("expected {wanted:?}, found {other:?}")),
        }
    }

    fn word(&mut self) -> Result<String, String> {
        match self.next() {
            Some(Token::Word(word)) => Ok(word),
            other => Err(format!("expected a name, found {other:?}")),
        }
    }

    fn query(&mut self) -> Result<QueryShape, String> {
        let name = self.word()?;
        let aggregation = match name.as_str() {
            "sum" => Some(Aggregation::Sum),
            "count" => Some(Aggregation::Count),
            "min" => Some(Aggregation::Min),
            "max" => Some(Aggregation::Max),
            "avg" => Some(Aggregation::Avg),
            _ => None,
        };
        let Some(aggregation) = aggregation else {
            return self.range_call(&name);
        };
        let mut by = Vec::new();
        let mut by_given = false;
        if let Some(Token::Word(word)) = self.peek() {
            if word == "by" {
                self.next();
                by = self.labels()?;
                by_given = true;
            } else {
                return Err(format!("'{word}' after {name}: only 'by' is accepted"));
            }
        }
        self.expect(Token::Open)?;
        let inner_name = self.word()?;
        let mut shape = self.range_call(&inner_name)?;
        self.expect(Token::Close)?;
        if !by_given {
            if let Some(Token::Word(word)) = self.peek() {
                if word == "by" {
                    self.next();
                    by = self.labels()?;
                } else {
                    return Err(format!("'{word}' after {name}(…): only 'by' is accepted"));
                }
            }
        }
        shape.outer = Some((aggregation, by));
        Ok(shape)
    }

    fn labels(&mut self) -> Result<Vec<String>, String> {
        self.expect(Token::Open)?;
        let mut labels = Vec::new();
        loop {
            match self.next() {
                Some(Token::Close) => break,
                Some(Token::Word(word)) => {
                    labels.push(word);
                    match self.next() {
                        Some(Token::Comma) => continue,
                        Some(Token::Close) => break,
                        other => return Err(format!("in a label list: {other:?}")),
                    }
                }
                other => return Err(format!("in a label list: {other:?}")),
            }
        }
        Ok(labels)
    }

    fn range_call(&mut self, name: &str) -> Result<QueryShape, String> {
        let function = match name {
            "sum_over_time" => RangeFunction::Sum,
            "count_over_time" => RangeFunction::Count,
            "min_over_time" => RangeFunction::Min,
            "max_over_time" => RangeFunction::Max,
            "avg_over_time" => RangeFunction::Avg,
            "rate" => RangeFunction::Rate,
            "increase" => RangeFunction::Increase,
            "quantile_over_time" => RangeFunction::Quantile(f64::NAN),
            other => return Err(format!("function '{other}' is not accepted")),
        };
        self.expect(Token::Open)?;
        let function = if let RangeFunction::Quantile(_) = function {
            let phi = match self.next() {
                Some(Token::Number(phi)) => phi,
                other => return Err(format!("quantile level: {other:?}")),
            };
            if !(0.0..=1.0).contains(&phi) {
                return Err(format!("quantile level {phi} is outside [0, 1]"));
            }
            self.expect(Token::Comma)?;
            RangeFunction::Quantile(phi)
        } else {
            function
        };
        let metric = self.word()?;
        if metric == "__name__" {
            return Err("a selector by __name__ is not accepted".into());
        }
        self.expect(Token::OpenBracket)?;
        let range_ms = match self.next() {
            Some(Token::Duration(ms)) => ms,
            other => return Err(format!("range: {other:?}")),
        };
        self.expect(Token::CloseBracket)?;
        self.expect(Token::Close)?;
        Ok(QueryShape {
            outer: None,
            function,
            metric,
            range_ms,
        })
    }
}

/// `identifier` as a SQL identifier: double-quoted, `"` doubled.
pub fn quoted(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn column_list(columns: &[String]) -> String {
    columns
        .iter()
        .map(|c| quoted(c))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `a, b, ` (with the trailing separator) or nothing for no columns.
fn leading(columns: &[String]) -> String {
    if columns.is_empty() {
        String::new()
    } else {
        format!("{}, ", column_list(columns))
    }
}

fn group_by(columns: &[String]) -> String {
    if columns.is_empty() {
        String::new()
    } else {
        format!(" GROUP BY {}", column_list(columns))
    }
}

fn partition_by(columns: &[String]) -> String {
    if columns.is_empty() {
        String::new()
    } else {
        format!("PARTITION BY {} ", column_list(columns))
    }
}

/// `(from_ms, to_ms]` on the `time` column.
pub fn window(from_ms: i64, to_ms: i64) -> String {
    format!("time > to_timestamp_millis({from_ms}) AND time <= to_timestamp_millis({to_ms})")
}

/// A sample's time in ms.
const TIME_MS: &str = "CAST(time AS BIGINT) / 1000000";

/// The `by` labels of `shape` that are tag columns; a label no series has
/// is empty in every group, so it is no column of the answer.
fn grouping(by: &[String], tags: &[String]) -> Vec<String> {
    by.iter()
        .filter(|label| tags.contains(label))
        .cloned()
        .collect()
}

/// The aggregate over `value` that `function` is over one group's rows.
fn row_aggregate(function: RangeFunction, approximate: bool) -> String {
    match function {
        RangeFunction::Sum => "sum(value)".into(),
        RangeFunction::Count => "CAST(count(value) AS DOUBLE)".into(),
        RangeFunction::Min => "min(value)".into(),
        RangeFunction::Max => "max(value)".into(),
        RangeFunction::Avg => "avg(value)".into(),
        RangeFunction::Quantile(phi) if approximate => {
            format!("approx_percentile_cont({phi}) WITHIN GROUP (ORDER BY value)")
        }
        RangeFunction::Quantile(phi) => {
            format!("percentile_cont({phi}) WITHIN GROUP (ORDER BY value)")
        }
        RangeFunction::Rate | RangeFunction::Increase => {
            unreachable!("a counter function is no row aggregate")
        }
    }
}

fn outer_aggregate(aggregation: Aggregation) -> &'static str {
    match aggregation {
        Aggregation::Sum => "sum(value)",
        Aggregation::Count => "CAST(count(value) AS DOUBLE)",
        Aggregation::Min => "min(value)",
        Aggregation::Max => "max(value)",
        Aggregation::Avg => "avg(value)",
    }
}

/// Whether `AGG by (G) (F(m[w]))` equals `F` over the rows of each group
/// `G` (a sum of sums or of counts, a max of maxima, a min of minima).
pub fn direct(shape: &QueryShape) -> bool {
    matches!(
        (shape.outer.as_ref().map(|(a, _)| *a), shape.function),
        (Some(Aggregation::Sum), RangeFunction::Sum)
            | (Some(Aggregation::Sum), RangeFunction::Count)
            | (Some(Aggregation::Max), RangeFunction::Max)
            | (Some(Aggregation::Min), RangeFunction::Min)
    )
}

/// The outer aggregation over `per_series` (columns `tags…, value`), or
/// `per_series` itself when there is none.
fn with_outer(shape: &QueryShape, per_series: String, tags: &[String]) -> String {
    match &shape.outer {
        None => per_series,
        Some((aggregation, by)) => {
            let groups = grouping(by, tags);
            format!(
                "SELECT {}{} AS value FROM ({per_series}){} HAVING count(*) > 0",
                leading(&groups),
                outer_aggregate(*aggregation),
                group_by(&groups)
            )
        }
    }
}

/// Native (and approximate) SQL of `shape` at `t_ms` over table `metric`
/// with tag columns `tags`; answer columns are labels then `value`.
pub fn query_time_sql(shape: &QueryShape, tags: &[String], t_ms: i64, approximate: bool) -> String {
    let table = quoted(&shape.metric);
    let from_ms = t_ms - shape.range_ms as i64;
    let rows = window(from_ms, t_ms);
    match shape.function {
        RangeFunction::Rate | RangeFunction::Increase => {
            let stats = format!(
                "SELECT {lead}count(*) AS n, min(t_ms) AS first_ms, max(t_ms) AS last_ms, \
                 first_value(value ORDER BY t_ms) AS v_first, \
                 sum(CASE WHEN prev IS NULL THEN 0.0 WHEN value < prev THEN value ELSE value - prev END) AS increase \
                 FROM (SELECT {lead}value, {TIME_MS} AS t_ms, \
                 LAG(value) OVER ({partition}ORDER BY time) AS prev FROM {table} WHERE {rows})\
                 {group} HAVING count(*) >= 2",
                lead = leading(tags),
                partition = partition_by(tags),
                group = group_by(tags),
            );
            with_outer(shape, extrapolated(shape, tags, &stats, t_ms), tags)
        }
        function => {
            if direct(shape) {
                let (_, by) = shape.outer.as_ref().expect("direct has an outer");
                let groups = grouping(by, tags);
                return format!(
                    "SELECT {}{} AS value FROM {table} WHERE {rows}{} HAVING count(value) > 0",
                    leading(&groups),
                    row_aggregate(function, approximate),
                    group_by(&groups)
                );
            }
            let per_series = format!(
                "SELECT {}{} AS value FROM {table} WHERE {rows}{} HAVING count(value) > 0",
                leading(tags),
                row_aggregate(function, approximate),
                group_by(tags)
            );
            with_outer(shape, per_series, tags)
        }
    }
}

/// Prometheus `extrapolatedRate` (`promql/functions.go`, v3.15.1) over
/// `stats`, which gives per series `n`, `first_ms`, `last_ms`, `v_first` and
/// the reset-corrected `increase` of its samples in `(t − range, t]` (at
/// least 2): the 1.1 × average-gap threshold first, then the zero-point
/// clamp; divided by the range in seconds for a rate.
fn extrapolated(shape: &QueryShape, tags: &[String], stats: &str, t_ms: i64) -> String {
    let range_ms = shape.range_ms as i64;
    let per_second = if shape.function == RangeFunction::Rate {
        format!(" / {}", range_ms as f64 / 1000.0)
    } else {
        String::new()
    };
    let lead = leading(tags);
    format!(
        "SELECT {lead}increase * (sampled + least(d_start, d_zero) + d_end) / sampled{per_second} AS value FROM (\
         SELECT {lead}increase, sampled, d_start, d_end, \
         CASE WHEN increase > 0 AND v_first >= 0 THEN sampled * v_first / increase ELSE d_start END AS d_zero FROM (\
         SELECT {lead}increase, v_first, sampled, \
         CASE WHEN start_gap >= 1.1 * avg_gap THEN avg_gap / 2 ELSE start_gap END AS d_start, \
         CASE WHEN end_gap >= 1.1 * avg_gap THEN avg_gap / 2 ELSE end_gap END AS d_end FROM (\
         SELECT {lead}increase, v_first, CAST(last_ms - first_ms AS DOUBLE) / 1000.0 AS sampled, \
         CAST(last_ms - first_ms AS DOUBLE) / 1000.0 / CAST(n - 1 AS DOUBLE) AS avg_gap, \
         CAST(first_ms - {from_ms} AS DOUBLE) / 1000.0 AS start_gap, \
         CAST({t_ms} - last_ms AS DOUBLE) / 1000.0 AS end_gap FROM ({stats}))))",
        from_ms = t_ms - range_ms,
    )
}

/// A downsampled table: what the plugin writes for one query, and how the
/// query reads it back.
#[derive(Debug, Clone, PartialEq)]
pub struct Downsample {
    /// The table the plugin writes, e.g. `downsampled_q4`.
    pub table: String,
    /// Bucket width in ms: rows of `(e − b, e]` are stored at `e`.
    pub bucket_ms: u64,
    /// Whether buckets are kept per group `G` (the direct form) rather than
    /// per series.
    pub per_group: bool,
}

/// The exact downsample of `shape` at buckets of `bucket_ms`, when InfluxDB
/// has one: none for a quantile (not decomposable into buckets).
pub fn downsample_of(shape: &QueryShape, query_id: &str, bucket_ms: u64) -> Option<Downsample> {
    if let RangeFunction::Quantile(_) = shape.function {
        return None;
    }
    Some(Downsample {
        table: format!("downsampled_{query_id}"),
        bucket_ms,
        per_group: direct(shape),
    })
}

/// The bucket columns the plugin writes for `function`: name and whether
/// it is an integer field.
pub fn bucket_fields(function: RangeFunction) -> Vec<(&'static str, bool)> {
    match function {
        RangeFunction::Sum | RangeFunction::Min | RangeFunction::Max => vec![("v", false)],
        RangeFunction::Count => vec![("c", true)],
        RangeFunction::Avg => vec![("s", false), ("c", true)],
        RangeFunction::Rate | RangeFunction::Increase => vec![
            ("n", true),
            ("first_ms", true),
            ("last_ms", true),
            ("first_v", false),
            ("last_v", false),
            ("inc", false),
        ],
        RangeFunction::Quantile(_) => Vec::new(),
    }
}

/// The key columns of `downsample`'s buckets: the groups of the direct form,
/// else the series' tags.
pub fn bucket_keys(shape: &QueryShape, downsample: &Downsample, tags: &[String]) -> Vec<String> {
    if downsample.per_group {
        let (_, by) = shape.outer.as_ref().expect("per group has an outer");
        grouping(by, tags)
    } else {
        tags.to_vec()
    }
}

/// The SQL the plugin runs after rows of `(from_ms, to_ms]` were written:
/// one row per key and bucket, with `bucket_ms` and [`bucket_fields`].
pub fn downsample_sql(
    shape: &QueryShape,
    downsample: &Downsample,
    tags: &[String],
    from_ms: i64,
    to_ms: i64,
) -> String {
    let table = quoted(&shape.metric);
    let keys = bucket_keys(shape, downsample, tags);
    let b = downsample.bucket_ms;
    let bucketed = format!(
        "SELECT {lead}value, time, {TIME_MS} AS t_ms, (({TIME_MS} - 1) / {b} + 1) * {b} AS bucket_ms \
         FROM {table} WHERE {rows}",
        lead = leading(&keys),
        rows = window(from_ms, to_ms),
    );
    let mut key_and_bucket = keys.clone();
    key_and_bucket.push("bucket_ms".into());
    let fields = match shape.function {
        RangeFunction::Sum => "sum(value) AS v".to_string(),
        RangeFunction::Min => "min(value) AS v".to_string(),
        RangeFunction::Max => "max(value) AS v".to_string(),
        RangeFunction::Count => "count(value) AS c".to_string(),
        RangeFunction::Avg => "sum(value) AS s, count(value) AS c".to_string(),
        RangeFunction::Rate | RangeFunction::Increase => {
            return format!(
                "SELECT {lead}bucket_ms, count(*) AS n, min(t_ms) AS first_ms, max(t_ms) AS last_ms, \
                 first_value(value ORDER BY t_ms) AS first_v, last_value(value ORDER BY t_ms) AS last_v, \
                 sum(CASE WHEN prev IS NULL THEN 0.0 WHEN value < prev THEN value ELSE value - prev END) AS inc \
                 FROM (SELECT {lead}bucket_ms, value, t_ms, \
                 LAG(value) OVER ({partition}ORDER BY t_ms) AS prev FROM ({bucketed})){group}",
                lead = leading(&keys),
                partition = partition_by(&key_and_bucket),
                group = group_by(&key_and_bucket),
            );
        }
        RangeFunction::Quantile(_) => unreachable!("no downsample of a quantile"),
    };
    format!(
        "SELECT {lead}bucket_ms, {fields} FROM ({bucketed}){group}",
        lead = leading(&keys),
        group = group_by(&key_and_bucket),
    )
}

/// The SQL of `shape` at `t_ms` reading `downsample` (bucket rows at their
/// end time, key columns `keys`); answer columns are labels then `value`.
pub fn downsampled_sql(
    shape: &QueryShape,
    downsample: &Downsample,
    keys: &[String],
    t_ms: i64,
) -> String {
    let table = quoted(&downsample.table);
    let rows = window(t_ms - shape.range_ms as i64, t_ms);
    let lead = leading(keys);
    let group = group_by(keys);
    match shape.function {
        RangeFunction::Rate | RangeFunction::Increase => {
            let stats = format!(
                "SELECT {lead}sum(n) AS n, min(first_ms) AS first_ms, max(last_ms) AS last_ms, \
                 first_value(first_v ORDER BY time) AS v_first, \
                 sum(inc + CASE WHEN prev_last IS NULL THEN 0.0 WHEN first_v < prev_last THEN first_v \
                 ELSE first_v - prev_last END) AS increase \
                 FROM (SELECT {lead}time, n, first_ms, last_ms, first_v, inc, \
                 LAG(last_v) OVER ({partition}ORDER BY time) AS prev_last FROM {table} WHERE {rows})\
                 {group} HAVING sum(n) >= 2",
                partition = partition_by(keys),
            );
            with_outer(shape, extrapolated(shape, keys, &stats, t_ms), keys)
        }
        function => {
            let combined = match function {
                RangeFunction::Sum => "sum(v)",
                RangeFunction::Min => "min(v)",
                RangeFunction::Max => "max(v)",
                RangeFunction::Count => "CAST(sum(c) AS DOUBLE)",
                RangeFunction::Avg => "sum(s) / CAST(sum(c) AS DOUBLE)",
                _ => unreachable!("handled above"),
            };
            let per_key =
                format!("SELECT {lead}{combined} AS value FROM {table} WHERE {rows}{group}");
            if downsample.per_group {
                per_key
            } else {
                with_outer(shape, per_key, keys)
            }
        }
    }
}

/// A line-protocol key part (measurement, tag key or value) escaped: `,`,
/// `=`, ` ` and `\` take a backslash (`=` only matters in tags, and is
/// escaped everywhere for simplicity, which line protocol allows).
pub fn push_escaped(out: &mut String, text: &str) {
    for c in text.chars() {
        if matches!(c, ',' | '=' | ' ' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
}

/// One line of line protocol: `metric,tag=v,… value=<v> <ts_ms>`, tags with
/// an empty value left out. Refuses a value line protocol cannot carry.
pub fn push_line(
    out: &mut String,
    metric: &str,
    tags: &[(&str, &str)],
    value: f64,
    ts_ms: i64,
) -> Result<(), String> {
    if !value.is_finite() {
        return Err(format!(
            "value {value} at {ts_ms} ms of {metric}: line protocol has no NaN or infinity"
        ));
    }
    push_escaped(out, metric);
    for (key, tag_value) in tags {
        if tag_value.is_empty() {
            continue;
        }
        out.push(',');
        push_escaped(out, key);
        out.push('=');
        push_escaped(out, tag_value);
    }
    // `{:?}` of an f64 always has a decimal point or an exponent, so the
    // field is a float, never an integer.
    let _ = writeln!(out, " value={value:?} {ts_ms}");
    Ok(())
}

/// Parses CSV (RFC 4180: quoted fields, doubled quotes) into rows.
pub fn parse_csv(text: &str) -> Result<Vec<Vec<String>>, String> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut chars = text.chars().peekable();
    let mut quoted_field = false;
    let mut in_quotes = false;
    let mut any = false;
    while let Some(c) = chars.next() {
        any = true;
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if field.is_empty() && !quoted_field => {
                in_quotes = true;
                quoted_field = true;
            }
            ',' => {
                row.push(std::mem::take(&mut field));
                quoted_field = false;
            }
            '\r' => {}
            '\n' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
                quoted_field = false;
                any = false;
            }
            c => field.push(c),
        }
    }
    if in_quotes {
        return Err("an unterminated quoted field".into());
    }
    if any {
        row.push(field);
        rows.push(row);
    }
    Ok(rows)
}

/// A CSV float as InfluxDB writes it: `NaN`, `inf`, `-inf` or a decimal.
pub fn parse_float(text: &str) -> Option<f64> {
    match text {
        "NaN" | "nan" => Some(f64::NAN),
        "inf" | "+inf" | "Infinity" => Some(f64::INFINITY),
        "-inf" | "-Infinity" => Some(f64::NEG_INFINITY),
        _ => text.parse().ok(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suite_texts_parse() {
        let shape = parse("avg by (job) (quantile_over_time(0.9, latency[1m]))").unwrap();
        assert_eq!(
            shape,
            QueryShape {
                outer: Some((Aggregation::Avg, vec!["job".into()])),
                function: RangeFunction::Quantile(0.9),
                metric: "latency".into(),
                range_ms: 60_000,
            }
        );
        let shape = parse("sum by (job) (rate(requests_total[1h]))").unwrap();
        assert_eq!(shape.function, RangeFunction::Rate);
        assert_eq!(shape.range_ms, 3_600_000);
        let shape = parse("max_over_time(latency[1m])").unwrap();
        assert_eq!(shape.outer, None);
        let shape = parse("sum(count_over_time(latency[90s])) by (job, instance)").unwrap();
        assert_eq!(
            shape.outer,
            Some((Aggregation::Sum, vec!["job".into(), "instance".into()]))
        );
        assert_eq!(shape.range_ms, 90_000);
        assert_eq!(
            parse("sum(increase(x[1h30m]))").unwrap().range_ms,
            5_400_000
        );
    }

    #[test]
    fn other_shapes_are_refused() {
        for text in [
            "latency",
            "latency[1m]",
            "max_over_time(latency{job=\"a\"}[1m])",
            "sum without (job) (rate(x[1m]))",
            "quantile_over_time(1.5, latency[1m])",
            "topk(3, rate(x[1m]))",
            "rate(x[1m]) * 2",
            "sum(sum(rate(x[1m])))",
            "irate(x[1m])",
            "max_over_time(latency[1m] offset 1m)",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn windows_are_left_open() {
        let shape = parse("max_over_time(latency[1m])").unwrap();
        let sql = query_time_sql(&shape, &["instance".into(), "job".into()], 120_000, false);
        assert!(sql
            .contains("time > to_timestamp_millis(60000) AND time <= to_timestamp_millis(120000)"));
        assert_eq!(
            sql,
            "SELECT \"instance\", \"job\", max(value) AS value FROM \"latency\" WHERE time > \
             to_timestamp_millis(60000) AND time <= to_timestamp_millis(120000) GROUP BY \
             \"instance\", \"job\" HAVING count(value) > 0"
        );
    }

    #[test]
    fn grouped_sums_read_rows_directly_and_quantiles_nest() {
        let tags = vec!["instance".to_string(), "job".to_string()];
        let sql = query_time_sql(
            &parse("sum by (job) (count_over_time(latency[1m]))").unwrap(),
            &tags,
            60_000,
            false,
        );
        assert!(sql
            .starts_with("SELECT \"job\", CAST(count(value) AS DOUBLE) AS value FROM \"latency\""));
        let sql = query_time_sql(
            &parse("avg by (job) (quantile_over_time(0.9, latency[1m]))").unwrap(),
            &tags,
            60_000,
            false,
        );
        assert!(sql.starts_with("SELECT \"job\", avg(value) AS value FROM (SELECT \"instance\", \"job\", percentile_cont(0.9) WITHIN GROUP (ORDER BY value)"), "{sql}");
        let approximate = query_time_sql(
            &parse("quantile_over_time(0.99, latency[1m])").unwrap(),
            &tags,
            60_000,
            true,
        );
        assert!(approximate.contains("approx_percentile_cont(0.99) WITHIN GROUP (ORDER BY value)"));
        // A `by` label no series has is no column.
        let sql = query_time_sql(
            &parse("sum by (zone) (sum_over_time(latency[1m]))").unwrap(),
            &tags,
            60_000,
            false,
        );
        assert!(
            sql.starts_with("SELECT sum(value) AS value FROM \"latency\""),
            "{sql}"
        );
    }

    #[test]
    fn rate_extrapolates_over_the_window() {
        let sql = query_time_sql(
            &parse("rate(requests_total[5m])").unwrap(),
            &["job".to_string()],
            600_000,
            false,
        );
        assert!(sql.contains("CAST(first_ms - 300000 AS DOUBLE) / 1000.0 AS start_gap"));
        assert!(sql.contains("CAST(600000 - last_ms AS DOUBLE) / 1000.0 AS end_gap"));
        assert!(sql.contains("/ sampled / 300 AS value"), "{sql}");
        assert!(sql.contains("HAVING count(*) >= 2"));
        let increase = query_time_sql(
            &parse("increase(requests_total[5m])").unwrap(),
            &["job".to_string()],
            600_000,
            false,
        );
        assert!(increase.contains("/ sampled AS value"));
    }

    #[test]
    fn downsamples_exist_except_for_quantiles() {
        let quantile = parse("quantile_over_time(0.5, latency[1m])").unwrap();
        assert_eq!(downsample_of(&quantile, "q1", 10_000), None);
        let sum = parse("sum by (job) (sum_over_time(latency[1m]))").unwrap();
        let downsample = downsample_of(&sum, "q1", 10_000).unwrap();
        assert!(downsample.per_group);
        let tags = vec!["instance".to_string(), "job".to_string()];
        assert_eq!(
            bucket_keys(&sum, &downsample, &tags),
            vec!["job".to_string()]
        );
        let sql = downsample_sql(&sum, &downsample, &tags, 0, 10_000);
        assert!(
            sql.contains("((CAST(time AS BIGINT) / 1000000 - 1) / 10000 + 1) * 10000 AS bucket_ms")
        );
        assert!(sql.ends_with("GROUP BY \"job\", \"bucket_ms\""), "{sql}");
        let read = downsampled_sql(&sum, &downsample, &["job".to_string()], 60_000);
        assert_eq!(
            read,
            "SELECT \"job\", sum(v) AS value FROM \"downsampled_q1\" WHERE time > \
             to_timestamp_millis(0) AND time <= to_timestamp_millis(60000) GROUP BY \"job\""
        );
        let rate = parse("sum by (job) (rate(requests_total[1m]))").unwrap();
        let downsample = downsample_of(&rate, "q5", 10_000).unwrap();
        assert!(!downsample.per_group);
        let read = downsampled_sql(&rate, &downsample, &tags, 60_000);
        assert!(
            read.contains("LAG(last_v) OVER (PARTITION BY \"instance\", \"job\" ORDER BY time)")
        );
        assert!(read.starts_with("SELECT \"job\", sum(value) AS value FROM ("));
    }

    #[test]
    fn line_protocol_escapes_and_refuses_non_finite_values() {
        let mut out = String::new();
        push_line(
            &mut out,
            "my metric",
            &[("job", "a,b=c d"), ("empty", ""), ("instance", "i\\1")],
            3.0,
            1_000,
        )
        .unwrap();
        assert_eq!(
            out,
            "my\\ metric,job=a\\,b\\=c\\ d,instance=i\\\\1 value=3.0 1000\n"
        );
        assert!(push_line(&mut out, "m", &[], f64::NAN, 1).is_err());
        assert!(push_line(&mut out, "m", &[], f64::INFINITY, 1).is_err());
    }

    #[test]
    fn csv_answers_parse() {
        let rows = parse_csv("job,value\n\"a,\"\"b\",1.5\n,NaN\nc,inf\n").unwrap();
        assert_eq!(
            rows,
            vec![
                vec!["job".to_string(), "value".into()],
                vec!["a,\"b".into(), "1.5".into()],
                vec!["".into(), "NaN".into()],
                vec!["c".into(), "inf".into()],
            ]
        );
        assert!(parse_float("NaN").unwrap().is_nan());
        assert_eq!(parse_float("-inf"), Some(f64::NEG_INFINITY));
        assert_eq!(parse_csv("").unwrap(), Vec::<Vec<String>>::new());
    }

    #[test]
    fn variants_name_modes() {
        assert_eq!(Mode::of_variant("influxdb3.native"), Some(Mode::Native));
        assert_eq!(
            Mode::of_variant("influxdb3.downsampled"),
            Some(Mode::Downsampled)
        );
        assert_eq!(
            Mode::of_variant("influxdb3.approximate"),
            Some(Mode::Approximate)
        );
        assert_eq!(Mode::of_variant("native"), None);
    }
}
