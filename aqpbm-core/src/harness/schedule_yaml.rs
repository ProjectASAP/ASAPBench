use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::Arc;

use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};

use crate::harness::schedule::{
    check_query, check_range, json_lines, kind_of, RequestKind, ScheduleEntry, ScheduleReadError,
    ScheduledQuery,
};
use crate::settings::settings;

pub const QUERY_SCHEDULE_VERSION: u32 = 1;

fn sum_ms(a: i64, b: i64) -> Result<i64, String> {
    a.checked_add(b)
        .ok_or_else(|| format!("{a} + {b} is outside the range of a 64-bit integer"))
}

fn difference_ms(a: i64, b: i64) -> Result<i64, String> {
    a.checked_sub(b)
        .ok_or_else(|| format!("{a} - {b} is outside the range of a 64-bit integer"))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuerySchedule {
    pub version: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub span: Option<ScheduleSpan>,
    pub queries: Vec<ScheduledQuery>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub repetitive: Vec<RepetitiveRequests>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub non_repetitive: Vec<NonRepetitiveItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ScheduleSpan {
    pub start_ms: i64,
    pub duration_ms: i64,
}

fn is_zero(value: &i64) -> bool {
    *value == 0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepetitiveRequests {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<RequestKind>,
    pub period_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub phase_ms: i64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub query_data_age_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_span_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_after_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_through_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NonRepetitiveRequest {
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<RequestKind>,
    pub offset_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query_data_age_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub range_span_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NonRepetitiveFile {
    pub from_file: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(untagged)]
pub enum NonRepetitiveItem {
    FromFile(NonRepetitiveFile),
    Request(NonRepetitiveRequest),
}

impl<'de> Deserialize<'de> for NonRepetitiveItem {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_norway::Value::deserialize(deserializer)?;
        let names_a_file = value
            .as_mapping()
            .is_some_and(|mapping| mapping.contains_key("from_file"));
        if names_a_file {
            serde_norway::from_value(value)
                .map(NonRepetitiveItem::FromFile)
                .map_err(D::Error::custom)
        } else {
            serde_norway::from_value(value)
                .map(NonRepetitiveItem::Request)
                .map_err(D::Error::custom)
        }
    }
}

pub struct ExpandedSchedule {
    pub queries: HashMap<String, Arc<ScheduledQuery>>,
    pub entries: Vec<ScheduleEntry>,
    /// Per entry, the period of the rule it repeats by; `None` for a single
    /// request.
    pub periods_ms: Vec<Option<i64>>,
    pub repetitive_requests: usize,
}

pub fn read_query_schedule(path: &Path) -> Result<QuerySchedule, ScheduleReadError> {
    let failed = |line: u64, message: String| ScheduleReadError {
        file: path.display().to_string(),
        line,
        message,
    };
    let text = std::fs::read_to_string(path).map_err(|error| failed(0, error.to_string()))?;
    let schedule: QuerySchedule = serde_norway::from_str(&text).map_err(|error| {
        failed(
            error.location().map_or(0, |at| at.line() as u64),
            error.to_string(),
        )
    })?;
    if schedule.version != QUERY_SCHEDULE_VERSION {
        return Err(failed(
            0,
            format!(
                "version {} is not {QUERY_SCHEDULE_VERSION}",
                schedule.version
            ),
        ));
    }
    Ok(schedule)
}

struct Timing {
    query_data_age_ms: i64,
    range_span_ms: Option<i64>,
    step_ms: Option<u64>,
    time_ms: Option<i64>,
    start_ms: Option<i64>,
    end_ms: Option<i64>,
}

fn entry_at(
    query: &ScheduledQuery,
    requested: Option<RequestKind>,
    class: &Option<String>,
    send_ms: i64,
    base_ms: i64,
    timing: &Timing,
) -> Result<ScheduleEntry, String> {
    let kind = kind_of(query, requested)?;
    let end_ms = match timing.end_ms {
        Some(end) => sum_ms(base_ms, end)?,
        None => difference_ms(send_ms, timing.query_data_age_ms)?,
    };
    let mut entry = ScheduleEntry {
        send_ms,
        query: query.id.clone(),
        kind: requested,
        class: class.clone(),
        time_ms: None,
        start_ms: None,
        end_ms: None,
        step_ms: timing.step_ms,
    };
    match kind {
        RequestKind::Instant => {
            entry.time_ms = Some(match timing.time_ms {
                Some(time) => sum_ms(base_ms, time)?,
                None => difference_ms(send_ms, timing.query_data_age_ms)?,
            });
        }
        RequestKind::Range | RequestKind::Labels | RequestKind::LabelValues => {
            let start_ms = match (timing.start_ms, timing.range_span_ms) {
                (Some(start), _) => sum_ms(base_ms, start)?,
                (None, Some(span)) => difference_ms(end_ms, span)?,
                (None, None) => {
                    return Err(format!(
                        "a {} request of query {} needs range_span_ms or start_ms",
                        kind.name(),
                        query.id
                    ))
                }
            };
            if kind == RequestKind::Range && !timing.step_ms.is_some_and(|step| step > 0) {
                return Err(format!(
                    "a range request of query {} needs a positive step_ms",
                    query.id
                ));
            }
            check_range(query, kind, start_ms, end_ms)?;
            entry.start_ms = Some(start_ms);
            entry.end_ms = Some(end_ms);
        }
    }
    Ok(entry)
}

fn non_repetitive_entry(
    queries: &HashMap<String, Arc<ScheduledQuery>>,
    request: &NonRepetitiveRequest,
    base_ms: i64,
) -> Result<ScheduleEntry, String> {
    let query = queries
        .get(&request.query)
        .ok_or_else(|| format!("query {} is not in queries", request.query))?;
    entry_at(
        query,
        request.kind,
        &request.class,
        sum_ms(base_ms, request.offset_ms)?,
        base_ms,
        &Timing {
            query_data_age_ms: request.query_data_age_ms.unwrap_or(0),
            range_span_ms: request.range_span_ms,
            step_ms: request.step_ms,
            time_ms: request.time_ms,
            start_ms: request.start_ms,
            end_ms: request.end_ms,
        },
    )
}

impl QuerySchedule {
    pub fn expand(&self, source: &str, root: &Path) -> Result<ExpandedSchedule, ScheduleReadError> {
        let failed = |message: String| ScheduleReadError {
            file: source.to_string(),
            line: 0,
            message,
        };
        let mut queries = HashMap::new();
        for (position, query) in self.queries.iter().enumerate() {
            check_query(query)
                .map_err(|message| failed(format!("queries[{position}]: {message}")))?;
            if queries
                .insert(query.id.clone(), Arc::new(query.clone()))
                .is_some()
            {
                return Err(failed(format!(
                    "queries[{position}]: query {} is listed twice",
                    query.id
                )));
            }
        }
        if let Some(span) = self.span.filter(|span| span.duration_ms < 0) {
            return Err(failed(format!(
                "span duration_ms {} is negative",
                span.duration_ms
            )));
        }
        let span = match (self.span, self.repetitive.is_empty()) {
            (Some(span), _) => span,
            (None, true) => ScheduleSpan {
                start_ms: 0,
                duration_ms: 0,
            },
            (None, false) => {
                return Err(failed(
                    "repetitive requests need a span: start_ms and duration_ms".into(),
                ))
            }
        };
        let base_ms = span.start_ms;
        let mut keyed: Vec<((i64, u8, usize), ScheduleEntry)> = Vec::new();
        for (position, rule) in self.repetitive.iter().enumerate() {
            let at = |message: String| failed(format!("repetitive[{position}]: {message}"));
            let query = queries
                .get(&rule.query)
                .ok_or_else(|| at(format!("query {} is not in queries", rule.query)))?;
            if rule.period_ms <= 0 {
                return Err(at(format!("period_ms {} is not positive", rule.period_ms)));
            }
            let timing = Timing {
                query_data_age_ms: rule.query_data_age_ms,
                range_span_ms: rule.range_span_ms,
                step_ms: rule.step_ms,
                time_ms: None,
                start_ms: None,
                end_ms: None,
            };
            entry_at(query, rule.kind, &rule.class, base_ms, base_ms, &timing).map_err(at)?;
            let mut lower_ms = base_ms;
            if let Some(after) = rule.active_after_ms {
                lower_ms = lower_ms.max(
                    sum_ms(base_ms, after)
                        .and_then(|ms| sum_ms(ms, 1))
                        .map_err(at)?,
                );
            }
            let mut upper_ms = sum_ms(base_ms, span.duration_ms).map_err(at)?;
            if let Some(through) = rule.active_through_ms {
                upper_ms = upper_ms.min(
                    sum_ms(base_ms, through)
                        .and_then(|ms| sum_ms(ms, 1))
                        .map_err(at)?,
                );
            }
            let first_ms = sum_ms(base_ms, rule.phase_ms).map_err(at)? as i128;
            let (lower_ms, upper_ms) = (lower_ms as i128, upper_ms as i128);
            let period_ms = rule.period_ms as i128;
            let skipped = if first_ms >= lower_ms {
                0
            } else {
                (lower_ms - first_ms + period_ms - 1) / period_ms
            };
            let start_ms = first_ms + skipped * period_ms;
            let count = if start_ms < upper_ms {
                (upper_ms - start_ms + period_ms - 1) / period_ms
            } else {
                0
            };
            if keyed.len() as i128 + count > settings().max_schedule_requests as i128 {
                return Err(at(format!(
                    "expands the schedule to more than {} requests; shorten the span or lengthen period_ms",
                    settings().max_schedule_requests
                )));
            }
            let mut send_ms = start_ms as i64;
            for _ in 0..count {
                let entry = entry_at(query, rule.kind, &rule.class, send_ms, base_ms, &timing)
                    .map_err(at)?;
                keyed.push(((send_ms, 0, position), entry));
                send_ms = send_ms.saturating_add(rule.period_ms);
            }
        }
        let repetitive_requests = keyed.len();
        let mut order = 0usize;
        let limit = settings().max_schedule_requests;
        let check_limit = |requests: usize| {
            if requests >= limit {
                return Err(format!(
                    "expands the schedule to more than {limit} requests"
                ));
            }
            Ok(())
        };
        for (position, item) in self.non_repetitive.iter().enumerate() {
            match item {
                NonRepetitiveItem::Request(request) => {
                    let entry = check_limit(keyed.len())
                        .and_then(|()| non_repetitive_entry(&queries, request, base_ms))
                        .map_err(|message| {
                            failed(format!("non_repetitive[{position}]: {message}"))
                        })?;
                    keyed.push(((entry.send_ms, 1, order), entry));
                    order += 1;
                }
                NonRepetitiveItem::FromFile(file) => {
                    json_lines(
                        &root.join(&file.from_file),
                        |_, request: NonRepetitiveRequest| {
                            check_limit(keyed.len())?;
                            let entry = non_repetitive_entry(&queries, &request, base_ms)?;
                            keyed.push(((entry.send_ms, 1, order), entry));
                            order += 1;
                            Ok(())
                        },
                    )?;
                }
            }
        }
        keyed.sort_by_key(|(key, _)| *key);
        Ok(ExpandedSchedule {
            queries,
            periods_ms: keyed
                .iter()
                .map(|((_, group, position), _)| {
                    (*group == 0).then(|| self.repetitive[*position].period_ms)
                })
                .collect(),
            entries: keyed.into_iter().map(|(_, entry)| entry).collect(),
            repetitive_requests,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Regularity {
    Exact,
    Tolerant { share: f64, tolerance_ms: i64 },
}

pub struct DerivedSchedule {
    pub schedule: QuerySchedule,
    pub non_repetitive: Vec<NonRepetitiveRequest>,
    pub repetitive_queries: usize,
}

#[derive(Debug, Clone, PartialEq)]
struct Shape {
    kind: RequestKind,
    class: Option<String>,
    query_data_age_ms: i64,
    range_span_ms: Option<i64>,
    step_ms: Option<u64>,
}

fn shape_of(query: &ScheduledQuery, entry: &ScheduleEntry) -> Result<Shape, String> {
    let kind = kind_of(query, entry.kind)?;
    let need = |value: Option<i64>, field: &str| {
        value.ok_or_else(|| {
            format!(
                "a {} request of query {} at {} needs {field}",
                kind.name(),
                query.id,
                entry.send_ms
            )
        })
    };
    let (end_ms, range_span_ms) = match kind {
        RequestKind::Instant => (need(entry.time_ms, "time_ms")?, None),
        _ => {
            let end_ms = need(entry.end_ms, "end_ms")?;
            (
                end_ms,
                Some(difference_ms(end_ms, need(entry.start_ms, "start_ms")?)?),
            )
        }
    };
    Ok(Shape {
        kind,
        class: entry.class.clone(),
        query_data_age_ms: difference_ms(entry.send_ms, end_ms)?,
        range_span_ms,
        step_ms: entry.step_ms,
    })
}

fn period_of(sends: &[i64], regularity: Regularity) -> Option<i64> {
    let mut gaps: Vec<i64> = sends
        .windows(2)
        .map(|pair| pair[1].checked_sub(pair[0]))
        .collect::<Option<_>>()?;
    let first = *gaps.first()?;
    if gaps.iter().any(|gap| *gap <= 0) {
        return None;
    }
    if gaps.iter().all(|gap| *gap == first) {
        return Some(first);
    }
    match regularity {
        Regularity::Exact => None,
        Regularity::Tolerant {
            share,
            tolerance_ms,
        } => {
            gaps.sort_unstable();
            let middle = gaps.len() / 2;
            let median = if gaps.len().is_multiple_of(2) {
                (gaps[middle - 1] as f64 + gaps[middle] as f64) / 2.0
            } else {
                gaps[middle] as f64
            };
            let close = gaps
                .iter()
                .filter(|gap| (**gap as f64 - median).abs() <= tolerance_ms as f64)
                .count();
            (close as f64 >= share * gaps.len() as f64).then_some(median.round() as i64)
        }
    }
}

struct Candidate {
    query: String,
    shape: Shape,
    positions: Vec<usize>,
    period_ms: i64,
    active: bool,
}

fn demote(candidate: &mut Candidate, rule_of: &mut [Option<usize>]) {
    candidate.active = false;
    for position in &candidate.positions {
        rule_of[*position] = None;
    }
}

fn runs_of_equal_send_times(entries: &[ScheduleEntry]) -> Vec<std::ops::Range<usize>> {
    let mut runs = Vec::new();
    let mut start = 0;
    while start < entries.len() {
        let mut end = start + 1;
        while end < entries.len() && entries[end].send_ms == entries[start].send_ms {
            end += 1;
        }
        runs.push(start..end);
        start = end;
    }
    runs
}

fn demote_rules_after_non_repetitive(
    runs: &[std::ops::Range<usize>],
    rule_of: &mut [Option<usize>],
    candidates: &mut [Candidate],
) {
    loop {
        let mut after_non_repetitive = Vec::new();
        for run in runs {
            let mut seen_non_repetitive = false;
            for position in run.clone() {
                match rule_of[position] {
                    Some(rule) if seen_non_repetitive => after_non_repetitive.push(rule),
                    Some(_) => {}
                    None => seen_non_repetitive = true,
                }
            }
        }
        if after_non_repetitive.is_empty() {
            return;
        }
        for rule in after_non_repetitive {
            if candidates[rule].active {
                demote(&mut candidates[rule], rule_of);
            }
        }
    }
}

fn order_ties(
    entries: &[ScheduleEntry],
    rule_of: &mut [Option<usize>],
    candidates: &mut [Candidate],
) -> Vec<usize> {
    let runs = runs_of_equal_send_times(entries);
    loop {
        demote_rules_after_non_repetitive(&runs, rule_of, candidates);
        let mut before: HashMap<usize, Vec<usize>> = HashMap::new();
        let mut waiting: BTreeMap<usize, usize> = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| candidate.active)
            .map(|(rule, _)| (rule, 0))
            .collect();
        for run in &runs {
            let rules: Vec<usize> = run
                .clone()
                .filter_map(|position| rule_of[position])
                .collect();
            for pair in rules.windows(2) {
                before.entry(pair[0]).or_default().push(pair[1]);
                *waiting.get_mut(&pair[1]).expect("an active rule") += 1;
            }
        }
        let mut ordered = Vec::new();
        while let Some(rule) = waiting
            .iter()
            .filter(|(_, count)| **count == 0)
            .map(|(rule, _)| *rule)
            .min_by_key(|rule| candidates[*rule].positions[0])
        {
            waiting.remove(&rule);
            ordered.push(rule);
            for next in before.get(&rule).into_iter().flatten() {
                if let Some(count) = waiting.get_mut(next) {
                    *count -= 1;
                }
            }
        }
        if waiting.is_empty() {
            return ordered;
        }
        let reaches_itself = |start: usize| {
            let mut stack = before.get(&start).cloned().unwrap_or_default();
            let mut seen = std::collections::HashSet::new();
            while let Some(rule) = stack.pop() {
                if rule == start {
                    return true;
                }
                if waiting.contains_key(&rule) && seen.insert(rule) {
                    stack.extend(before.get(&rule).into_iter().flatten().copied());
                }
            }
            false
        };
        let on_a_cycle: Vec<usize> = waiting
            .keys()
            .copied()
            .filter(|rule| reaches_itself(*rule))
            .collect();
        let kept_after_demoting = |rule: usize, candidates: &[Candidate]| {
            let mut trial_rule_of = rule_of.to_owned();
            let mut trial: Vec<Candidate> = candidates
                .iter()
                .map(|candidate| Candidate {
                    query: String::new(),
                    shape: candidate.shape.clone(),
                    positions: candidate.positions.clone(),
                    period_ms: candidate.period_ms,
                    active: candidate.active,
                })
                .collect();
            demote(&mut trial[rule], &mut trial_rule_of);
            demote_rules_after_non_repetitive(&runs, &mut trial_rule_of, &mut trial);
            trial_rule_of.iter().filter(|rule| rule.is_some()).count()
        };
        let rule = on_a_cycle
            .iter()
            .copied()
            .max_by_key(|rule| {
                (
                    kept_after_demoting(*rule, candidates),
                    candidates[*rule].positions[0],
                )
            })
            .expect("a rule on a cycle");
        demote(&mut candidates[rule], rule_of);
    }
}

pub fn derive_query_schedule(
    name: &str,
    queries: Vec<ScheduledQuery>,
    entries: &[ScheduleEntry],
    regularity: Regularity,
) -> Result<DerivedSchedule, String> {
    let by_id: HashMap<&str, &ScheduledQuery> = queries
        .iter()
        .map(|query| (query.id.as_str(), query))
        .collect();
    let mut shapes = Vec::with_capacity(entries.len());
    for entry in entries {
        let query = by_id
            .get(entry.query.as_str())
            .ok_or_else(|| format!("query {} is not in the queries", entry.query))?;
        shapes.push(shape_of(query, entry)?);
    }
    let start_ms = entries.first().map_or(0, |entry| entry.send_ms);
    let duration_ms = match entries.last() {
        Some(entry) => sum_ms(difference_ms(entry.send_ms, start_ms)?, 1)?,
        None => 0,
    };
    let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
    let mut group_of: HashMap<&str, usize> = HashMap::new();
    for (position, entry) in entries.iter().enumerate() {
        let group = *group_of.entry(entry.query.as_str()).or_insert_with(|| {
            groups.push((entry.query.clone(), Vec::new()));
            groups.len() - 1
        });
        groups[group].1.push(position);
    }
    let mut candidates = Vec::new();
    let mut rule_of = vec![None; entries.len()];
    for (query, positions) in groups {
        let shape = &shapes[positions[0]];
        if positions.len() < 2 || positions.iter().any(|p| shapes[*p] != *shape) {
            continue;
        }
        let sends: Vec<i64> = positions.iter().map(|p| entries[*p].send_ms).collect();
        let Some(period_ms) = period_of(&sends, regularity) else {
            continue;
        };
        for position in &positions {
            rule_of[*position] = Some(candidates.len());
        }
        candidates.push(Candidate {
            query,
            shape: shape.clone(),
            positions,
            period_ms,
            active: true,
        });
    }
    let ordered = match regularity {
        Regularity::Exact => order_ties(entries, &mut rule_of, &mut candidates),
        Regularity::Tolerant { .. } => (0..candidates.len()).collect(),
    };
    let kind_field = |query: &str, kind: RequestKind| {
        (by_id.get(query).map(|q| q.kind) != Some(kind)).then_some(kind)
    };
    let repetitive: Vec<RepetitiveRequests> = ordered
        .iter()
        .map(|rule| {
            let candidate = &candidates[*rule];
            let first_ms = entries[candidate.positions[0]].send_ms;
            let last_ms = entries[*candidate.positions.last().expect("two or more")].send_ms;
            RepetitiveRequests {
                query: candidate.query.clone(),
                class: candidate.shape.class.clone(),
                kind: kind_field(&candidate.query, candidate.shape.kind),
                period_ms: candidate.period_ms,
                phase_ms: first_ms - start_ms,
                query_data_age_ms: candidate.shape.query_data_age_ms,
                range_span_ms: candidate.shape.range_span_ms,
                step_ms: candidate.shape.step_ms,
                active_after_ms: None,
                active_through_ms: (last_ms.saturating_add(candidate.period_ms)
                    < start_ms.saturating_add(duration_ms))
                .then_some(last_ms - start_ms),
            }
        })
        .collect();
    let non_repetitive: Vec<NonRepetitiveRequest> = entries
        .iter()
        .zip(&shapes)
        .zip(&rule_of)
        .filter(|(_, rule)| rule.is_none())
        .map(|((entry, shape), _)| NonRepetitiveRequest {
            query: entry.query.clone(),
            class: shape.class.clone(),
            kind: kind_field(&entry.query, shape.kind),
            offset_ms: entry.send_ms - start_ms,
            query_data_age_ms: (shape.query_data_age_ms != 0).then_some(shape.query_data_age_ms),
            range_span_ms: shape.range_span_ms,
            step_ms: shape.step_ms,
            time_ms: None,
            start_ms: None,
            end_ms: None,
        })
        .collect();
    Ok(DerivedSchedule {
        repetitive_queries: repetitive.len(),
        schedule: QuerySchedule {
            version: QUERY_SCHEDULE_VERSION,
            name: name.to_string(),
            span: Some(ScheduleSpan {
                start_ms,
                duration_ms,
            }),
            queries,
            repetitive,
            non_repetitive: Vec::new(),
        },
        non_repetitive,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::harness::engine::Request;
    use crate::harness::schedule::{
        read_queries, read_requests, read_schedule, ScheduleFiles, ScheduleFilter, ScheduledRequest,
    };

    fn scratch(name: &str) -> std::path::PathBuf {
        let directory =
            std::env::temp_dir().join(format!("schedule-yaml-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).unwrap();
        directory
    }

    const QUERIES_YAML: &str = r#"
queries:
  - {id: up, kind: instant, texts: [{language: PromQl, text: up}], lookback_ms: 60000}
  - {id: rate, kind: range, texts: [{language: PromQl, text: "rate(x[1m])"}]}
  - {id: names, kind: labels, matchers: [up]}
"#;

    fn yaml_files(filter: ScheduleFilter) -> ScheduleFiles {
        ScheduleFiles {
            queries: None,
            requests: None,
            query_schedule: Some("s.yaml".into()),
            filter,
        }
    }

    fn expand_yaml(name: &str, body: &str) -> Result<Vec<ScheduledRequest>, ScheduleReadError> {
        let root = scratch(name);
        std::fs::write(
            root.join("s.yaml"),
            format!("version: 1\nname: t\n{QUERIES_YAML}{body}"),
        )
        .unwrap();
        read_schedule(&yaml_files(ScheduleFilter::default()), &root)
    }

    fn summary(requests: &[ScheduledRequest]) -> Vec<(u64, i64, &str, i64)> {
        requests
            .iter()
            .map(|r| {
                (
                    r.index,
                    r.send_ms,
                    r.query.id.as_str(),
                    r.request.query_end_ms(),
                )
            })
            .collect()
    }

    #[test]
    fn repeats_at_each_period_from_the_phase_within_the_span_and_active_bounds() {
        let requests = expand_yaml(
            "period",
            r#"
span: {start_ms: 1000, duration_ms: 10000}
repetitive:
  - {query: up, period_ms: 3000, phase_ms: 500, query_data_age_ms: 100}
  - {query: up, class: rule, period_ms: 2000, active_after_ms: 2000, active_through_ms: 6000}
"#,
        )
        .unwrap();
        assert_eq!(
            summary(&requests),
            vec![
                (1, 1500, "up", 1400),
                (2, 4500, "up", 4400),
                (3, 5000, "up", 5000),
                (4, 7000, "up", 7000),
                (5, 7500, "up", 7400),
                (6, 10500, "up", 10400),
            ]
        );
        assert_eq!(requests[2].class.as_deref(), Some("rule"));
    }

    #[test]
    fn converts_age_and_span_and_keeps_explicit_times() {
        let requests = expand_yaml(
            "times",
            r#"
span: {start_ms: 1000, duration_ms: 1}
non_repetitive:
  - {query: rate, offset_ms: 500, query_data_age_ms: 200, range_span_ms: 3000, step_ms: 100}
  - {query: names, offset_ms: 600, start_ms: 10, end_ms: 20}
  - {query: rate, kind: instant, offset_ms: 700, time_ms: 30, step_ms: 5}
"#,
        )
        .unwrap();
        assert_eq!(
            requests[0].request,
            Request::Range {
                texts: requests[0].query.texts.clone().into(),
                start_ms: -1700,
                end_ms: 1300,
                step_ms: 100
            }
        );
        assert!(matches!(
            requests[1].request,
            Request::Labels {
                start_ms: 1010,
                end_ms: 1020,
                ..
            }
        ));
        assert!(matches!(
            requests[2].request,
            Request::Instant {
                time_ms: 1030,
                step_ms: Some(5),
                ..
            }
        ));
    }

    #[test]
    fn requests_sent_together_put_repeating_ones_first_in_file_order() {
        let root = scratch("ties");
        std::fs::write(
            root.join("more.jsonl"),
            "{\"query\":\"up\",\"class\":\"file\",\"offset_ms\":0}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("s.yaml"),
            format!(
                "version: 1\nname: t\n{QUERIES_YAML}{}",
                r#"
span: {start_ms: 0, duration_ms: 10}
repetitive:
  - {query: up, class: second, period_ms: 100}
  - {query: up, class: third, period_ms: 100}
non_repetitive:
  - {query: up, class: inline, offset_ms: 0}
  - {from_file: more.jsonl}
  - {query: up, class: first, offset_ms: -1}
"#
            ),
        )
        .unwrap();
        let requests = read_schedule(&yaml_files(ScheduleFilter::default()), &root).unwrap();
        let classes: Vec<_> = requests
            .iter()
            .map(|r| (r.index, r.class.as_deref().unwrap()))
            .collect();
        assert_eq!(
            classes,
            vec![
                (1, "first"),
                (2, "second"),
                (3, "third"),
                (4, "inline"),
                (5, "file")
            ]
        );
    }

    #[test]
    fn refuses_malformed_schedules_and_says_where() {
        let error = |name: &str, body: &str| expand_yaml(name, body).unwrap_err().to_string();
        assert!(error("unknown", "span: {start_ms: 0, duration_ms: 1, end: 3}\n").contains("end"));
        assert!(
            error("no-span", "repetitive:\n  - {query: up, period_ms: 10}\n")
                .contains("need a span")
        );
        assert!(error(
            "no-query",
            "span: {start_ms: 0, duration_ms: 1}\nrepetitive:\n  - {query: gone, period_ms: 10}\n"
        )
        .contains("repetitive[0]: query gone"));
        assert!(error(
            "kind",
            "non_repetitive:\n  - {query: up, kind: labels, offset_ms: 0}\n"
        )
        .contains("non_repetitive[0]: a labels request cannot run"));
        assert!(error(
            "step",
            "span: {start_ms: 0, duration_ms: 1}\nrepetitive:\n  - {query: rate, period_ms: 10, range_span_ms: 5}\n"
        )
        .contains("positive step_ms"));
        assert!(error(
            "span",
            "span: {start_ms: 0, duration_ms: 1}\nrepetitive:\n  - {query: names, period_ms: 10}\n"
        )
        .contains("range_span_ms"));
        assert!(error(
            "period",
            "span: {start_ms: 0, duration_ms: 1}\nrepetitive:\n  - {query: up, period_ms: 0}\n"
        )
        .contains("period_ms 0"));
        assert!(error(
            "unknown-item",
            "non_repetitive:\n  - {query: up, offset_ms: 0, send_ms: 3}\n"
        )
        .contains("send_ms"));
        assert!(error(
            "backwards",
            "non_repetitive:\n  - {query: names, offset_ms: 0, start_ms: 20, end_ms: 10}\n"
        )
        .contains(
            "non_repetitive[0]: a labels request of query names starts at 20, after its end 10"
        ));
        assert!(error(
            "negative-span",
            "span: {start_ms: 0, duration_ms: 1}\nrepetitive:\n  - {query: names, period_ms: 10, range_span_ms: -5}\n"
        )
        .contains("repetitive[0]: a labels request of query names starts at 5, after its end 0"));
        let twice = expand_yaml(
            "twice",
            "  - {id: up, kind: instant, texts: [{language: PromQl, text: up}]}\n",
        )
        .unwrap_err();
        assert!(twice.to_string().contains("listed twice"), "{twice}");
        let root = scratch("bad-line");
        std::fs::write(
            root.join("more.jsonl"),
            "{\"query\":\"up\",\"offset_ms\":0}\n{\"query\":\"up\"}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("s.yaml"),
            format!("version: 1\nname: t\n{QUERIES_YAML}non_repetitive:\n  - {{from_file: more.jsonl}}\n"),
        )
        .unwrap();
        let error = read_schedule(&yaml_files(ScheduleFilter::default()), &root).unwrap_err();
        assert!(
            error.file.ends_with("more.jsonl") && error.line == 2,
            "{error}"
        );
        let both = ScheduleFiles {
            queries: Some("q".into()),
            ..yaml_files(ScheduleFilter::default())
        };
        assert!(read_schedule(&both, &root).is_err());
    }

    const ROUND_TRIP_QUERIES: &str = concat!(
        r#"{"id":"strict","kind":"instant","texts":[{"language":"PromQl","text":"up"}]}"#,
        "\n",
        r#"{"id":"jitter","kind":"instant","texts":[{"language":"PromQl","text":"up"}]}"#,
        "\n",
        r#"{"id":"gap","kind":"range","texts":[{"language":"PromQl","text":"rate(x[1m])"}]}"#,
        "\n",
        r#"{"id":"once","kind":"instant","texts":[{"language":"PromQl","text":"up"}]}"#,
        "\n",
        r#"{"id":"sql","kind":"instant","texts":[{"language":"Sql","text":"SELECT 1","dialect":"clickhouse"}]}"#,
        "\n",
        r#"{"id":"names","kind":"labels","matchers":["up"]}"#,
        "\n",
        r#"{"id":"values","kind":"label_values","label":"job","limit":5}"#,
        "\n",
        r#"{"id":"both","kind":"range","texts":[{"language":"PromQl","text":"x"}]}"#,
        "\n",
        r#"{"id":"late","kind":"instant","texts":[{"language":"PromQl","text":"up"}]}"#,
        "\n"
    );

    fn round_trip_requests() -> String {
        let mut lines: Vec<(i64, i64, String)> = Vec::new();
        for t in (0..10).map(|k| 1000 + k * 1000) {
            let mut add = |order: i64, send: i64, line: String| lines.push((send, order, line));
            add(
                0,
                t,
                format!(
                    r#"{{"send_ms":{t},"query":"strict","class":"rule","time_ms":{}}}"#,
                    t - 50
                ),
            );
            add(
                1,
                t,
                format!(r#"{{"send_ms":{t},"query":"sql","class":"rule","time_ms":{t}}}"#),
            );
            add(
                2,
                t,
                format!(
                    r#"{{"send_ms":{t},"query":"names","start_ms":{},"end_ms":{t}}}"#,
                    t - 600
                ),
            );
            add(
                if t == 3000 { 4 } else { 3 },
                t,
                format!(
                    r#"{{"send_ms":{t},"query":"values","start_ms":{},"end_ms":{t}}}"#,
                    t - 1000
                ),
            );
            add(
                if t == 3000 { 3 } else { 4 },
                t,
                format!(r#"{{"send_ms":{t},"query":"late","time_ms":{t}}}"#),
            );
            if t != 4000 {
                add(
                    5,
                    t,
                    format!(
                        r#"{{"send_ms":{t},"query":"gap","start_ms":{},"end_ms":{t},"step_ms":100}}"#,
                        t - 300
                    ),
                );
            }
            let kind = if t % 2000 == 0 { "range" } else { "instant" };
            add(
                6,
                t,
                format!(
                    r#"{{"send_ms":{t},"query":"both","kind":"{kind}","start_ms":0,"end_ms":{t},"step_ms":10,"time_ms":{t}}}"#
                ),
            );
            let jittered = t + [0, 7, 0, 3, 0, 0, 11, 0, 0, 0][(t / 1000 - 1) as usize];
            add(
                7,
                jittered,
                format!(r#"{{"send_ms":{jittered},"query":"jitter","time_ms":{jittered}}}"#),
            );
        }
        lines.push((
            2000,
            100,
            r#"{"send_ms":2000,"query":"once","time_ms":1999}"#.into(),
        ));
        lines.sort();
        lines.into_iter().map(|(_, _, line)| line + "\n").collect()
    }

    fn jsonl_files(filter: ScheduleFilter) -> ScheduleFiles {
        ScheduleFiles {
            queries: Some("q.jsonl".into()),
            requests: Some("r.jsonl".into()),
            query_schedule: None,
            filter,
        }
    }

    fn derived_root(name: &str, regularity: Regularity) -> (std::path::PathBuf, DerivedSchedule) {
        let root = scratch(name);
        std::fs::write(root.join("q.jsonl"), ROUND_TRIP_QUERIES).unwrap();
        std::fs::write(root.join("r.jsonl"), round_trip_requests()).unwrap();
        let queries = read_queries(&root.join("q.jsonl")).unwrap();
        let mut queries: Vec<ScheduledQuery> =
            queries.into_values().map(|q| (*q).clone()).collect();
        queries.sort_by(|a, b| a.id.cmp(&b.id));
        let entries = read_requests(&root.join("r.jsonl")).unwrap();
        let derived = derive_query_schedule("t", queries, &entries, regularity).unwrap();
        let mut schedule = derived.schedule.clone();
        schedule.non_repetitive = derived
            .non_repetitive
            .iter()
            .cloned()
            .map(NonRepetitiveItem::Request)
            .collect();
        std::fs::write(
            root.join("s.yaml"),
            serde_norway::to_string(&schedule).unwrap(),
        )
        .unwrap();
        (root, derived)
    }

    #[test]
    fn exact_derivation_expands_back_to_the_same_requests() {
        let (root, derived) = derived_root("round-trip", Regularity::Exact);
        let rules: Vec<&str> = derived
            .schedule
            .repetitive
            .iter()
            .map(|rule| rule.query.as_str())
            .collect();
        assert_eq!(rules, vec!["strict", "sql", "names"]);
        let before = read_schedule(&jsonl_files(ScheduleFilter::default()), &root).unwrap();
        // Only the rules of the schedule file know a request's period.
        let without_periods = |mut requests: Vec<ScheduledRequest>| {
            for request in &mut requests {
                request.period_ms = None;
            }
            requests
        };
        let after = read_schedule(&yaml_files(ScheduleFilter::default()), &root).unwrap();
        assert!(after.iter().any(|request| request.period_ms.is_some()));
        assert_eq!(before, without_periods(after));
        let filters = [
            ScheduleFilter {
                after_ms: Some(2000),
                through_ms: Some(7000),
                ..ScheduleFilter::default()
            },
            ScheduleFilter {
                classes: vec!["rule".into()],
                ..ScheduleFilter::default()
            },
            ScheduleFilter {
                kinds: vec![RequestKind::Range],
                ..ScheduleFilter::default()
            },
            ScheduleFilter {
                queries: vec!["gap".into(), "once".into()],
                ..ScheduleFilter::default()
            },
            ScheduleFilter {
                sample_fraction: Some(0.3),
                sample_seed: 7,
                ..ScheduleFilter::default()
            },
        ];
        for filter in filters {
            let before = read_schedule(&jsonl_files(filter.clone()), &root).unwrap();
            let after = read_schedule(&yaml_files(filter.clone()), &root).unwrap();
            assert!(!after.is_empty(), "{filter:?}");
            assert_eq!(before, without_periods(after), "{filter:?}");
        }
    }

    #[test]
    fn a_request_sent_before_repeating_ones_at_the_same_time_keeps_them_one_by_one() {
        let queries: Vec<ScheduledQuery> = ["a", "b"]
            .into_iter()
            .map(|id| {
                serde_json::from_str(&format!(
                    r#"{{"id":"{id}","kind":"instant","texts":[{{"language":"PromQl","text":"up"}}]}}"#
                ))
                .unwrap()
            })
            .collect();
        let entry = |send_ms: i64, query: &str| ScheduleEntry {
            send_ms,
            query: query.into(),
            kind: None,
            class: None,
            time_ms: Some(send_ms),
            start_ms: None,
            end_ms: None,
            step_ms: None,
        };
        let entries = vec![
            entry(0, "b"),
            entry(0, "a"),
            entry(3, "b"),
            entry(10, "a"),
            entry(10, "b"),
            entry(20, "a"),
        ];
        let derived = derive_query_schedule("t", queries, &entries, Regularity::Exact).unwrap();
        assert!(derived.schedule.repetitive.is_empty());
        assert_eq!(derived.non_repetitive.len(), 6);
    }

    fn instant_queries(ids: &[&str]) -> Vec<ScheduledQuery> {
        ids.iter()
            .map(|id| {
                serde_json::from_str(&format!(
                    r#"{{"id":"{id}","kind":"instant","texts":[{{"language":"PromQl","text":"up"}}]}}"#
                ))
                .unwrap()
            })
            .collect()
    }

    fn instant_entries(sends: &[(i64, &str)]) -> Vec<ScheduleEntry> {
        sends
            .iter()
            .map(|(send_ms, query)| ScheduleEntry {
                send_ms: *send_ms,
                query: (*query).into(),
                kind: None,
                class: None,
                time_ms: Some(*send_ms),
                start_ms: None,
                end_ms: None,
                step_ms: None,
            })
            .collect()
    }

    #[test]
    fn requests_sent_in_the_same_millisecond_are_never_folded_into_a_rule() {
        let entries = instant_entries(&[
            (0, "burst"),
            (0, "burst"),
            (1000, "burst"),
            (2000, "burst"),
            (3000, "burst"),
            (4000, "burst"),
            (5000, "burst"),
        ]);
        let tolerant = Regularity::Tolerant {
            share: 0.5,
            tolerance_ms: 1000,
        };
        for regularity in [Regularity::Exact, tolerant] {
            let derived =
                derive_query_schedule("t", instant_queries(&["burst"]), &entries, regularity)
                    .unwrap();
            assert!(derived.schedule.repetitive.is_empty(), "{regularity:?}");
            assert_eq!(
                derived.non_repetitive.len(),
                entries.len(),
                "{regularity:?}"
            );
        }
    }

    #[test]
    fn tolerant_derivation_folds_whatever_exact_derivation_folds() {
        let entries =
            instant_entries(&[(0, "pair"), (0, "steady"), (700, "pair"), (1000, "steady")]);
        let tolerant = Regularity::Tolerant {
            share: 0.9,
            tolerance_ms: 10,
        };
        for regularity in [Regularity::Exact, tolerant] {
            let derived = derive_query_schedule(
                "t",
                instant_queries(&["pair", "steady"]),
                &entries,
                regularity,
            )
            .unwrap();
            let periods: Vec<(&str, i64)> = derived
                .schedule
                .repetitive
                .iter()
                .map(|rule| (rule.query.as_str(), rule.period_ms))
                .collect();
            assert_eq!(
                periods,
                vec![("pair", 700), ("steady", 1000)],
                "{regularity:?}"
            );
            assert!(derived.non_repetitive.is_empty());
        }
    }

    #[test]
    fn refuses_times_outside_64_bit_integers_and_too_many_requests() {
        let error = |name: &str, body: &str| expand_yaml(name, body).unwrap_err().to_string();
        let near_end = i64::MAX - 10;
        assert!(error(
            "duration-overflow",
            &format!("span: {{start_ms: {near_end}, duration_ms: 100}}\nrepetitive:\n  - {{query: up, period_ms: 10}}\n")
        )
        .contains("repetitive[0]: "));
        assert!(error(
            "phase-overflow",
            &format!("span: {{start_ms: 1, duration_ms: 100}}\nrepetitive:\n  - {{query: up, period_ms: 10, phase_ms: {}}}\n", i64::MAX)
        )
        .contains("outside the range of a 64-bit integer"));
        assert!(error(
            "age-overflow",
            &format!("span: {{start_ms: {}, duration_ms: 100}}\nrepetitive:\n  - {{query: up, period_ms: 10, query_data_age_ms: 10}}\n", i64::MIN)
        )
        .contains("outside the range of a 64-bit integer"));
        assert!(error(
            "offset-overflow",
            &format!("span: {{start_ms: {near_end}, duration_ms: 1}}\nnon_repetitive:\n  - {{query: up, offset_ms: 100}}\n")
        )
        .contains("non_repetitive[0]: "));
        assert!(error(
            "too-many",
            "span: {start_ms: 0, duration_ms: 1000000000000}\nrepetitive:\n  - {query: up, period_ms: 1}\n"
        )
        .contains(&format!("more than {} requests", settings().max_schedule_requests)));
        let last = expand_yaml(
            "last-period",
            &format!("span: {{start_ms: {}, duration_ms: 10}}\nrepetitive:\n  - {{query: up, period_ms: 4}}\n", i64::MAX - 10),
        )
        .unwrap();
        assert_eq!(last.len(), 3);
    }

    #[test]
    fn tolerant_derivation_folds_jittered_queries_and_changes_their_requests() {
        let (root, derived) = derived_root(
            "tolerant",
            Regularity::Tolerant {
                share: 0.9,
                tolerance_ms: 1000,
            },
        );
        assert!(derived
            .schedule
            .repetitive
            .iter()
            .any(|rule| rule.query == "gap"));
        let before = read_schedule(&jsonl_files(ScheduleFilter::default()), &root).unwrap();
        let after = read_schedule(&yaml_files(ScheduleFilter::default()), &root).unwrap();
        assert_ne!(before, after);
    }
}
