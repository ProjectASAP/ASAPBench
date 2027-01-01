//! PromQL's `rate` and `increase` in MetricsQL, for a VictoriaMetrics arm that
//! is the truth of a comparison.
//!
//! VictoriaMetrics' own `rate` and `increase` read the last sample before the
//! window and do not extrapolate. Prometheus reads the samples in the window
//! only and extrapolates their change to the window's edges
//! (`extrapolatedRate`, Prometheus 3). [`with_promql_rates`] writes that
//! computation out as an expression over `increase_prometheus`, the change
//! between the first and the last sample in the window with counter resets
//! corrected. One difference remains: VictoriaMetrics takes a counter that
//! drops by less than 1/8 for one that did not change, and Prometheus takes
//! every drop for a reset.

use std::sync::Arc;

use aqpbm_core::harness::engine::{QueryLanguage, QueryText, Request};

use crate::prometheus_api::query_text_arm::is_bare_selector;

/// The request with its PromQL text written out by [`with_promql_rates`].
pub fn request_with_promql_rates(request: &Request) -> Result<Request, String> {
    let mut request = request.clone();
    let (Request::Instant { texts, .. } | Request::Range { texts, .. }) = &mut request else {
        return Ok(request);
    };
    let written_out: Result<Arc<[QueryText]>, String> = texts
        .iter()
        .filter(|text| text.language == QueryLanguage::PromQl)
        .map(|text| {
            Ok(QueryText {
                text: with_promql_rates(&text.text)?,
                ..text.clone()
            })
        })
        .collect();
    *texts = written_out?;
    Ok(request)
}

/// The query with every `rate(selector[window])` and
/// `increase(selector[window])` computed as Prometheus computes it. An error
/// for one over anything else, such as a subquery or an offset.
pub fn with_promql_rates(text: &str) -> Result<String, String> {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(next) = rest.chars().next() {
        if matches!(next, '"' | '\'' | '`') {
            let end = quoted_end(rest);
            out.push_str(&rest[..end]);
            rest = &rest[end..];
            continue;
        }
        let word = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == ':'))
            .unwrap_or(rest.len());
        if word == 0 {
            out.push(next);
            rest = &rest[next.len_utf8()..];
            continue;
        }
        let (name, after) = rest.split_at(word);
        let arguments = after.trim_start();
        let function = name.to_ascii_lowercase();
        if arguments.starts_with('(') && (function == "rate" || function == "increase") {
            let end = closing_parenthesis(arguments)
                .ok_or_else(|| format!("{name} without its closing parenthesis in {text}"))?;
            out.push_str(&extrapolated(&function, &arguments[1..end])?);
            rest = &arguments[end + 1..];
        } else {
            out.push_str(name);
            rest = after;
        }
    }
    Ok(out)
}

/// The length of the quoted string `text` starts with.
fn quoted_end(text: &str) -> usize {
    let quote = text.as_bytes()[0];
    let mut escaped = false;
    for (at, byte) in text.bytes().enumerate().skip(1) {
        if escaped {
            escaped = false;
        } else if byte == b'\\' && quote != b'`' {
            escaped = true;
        } else if byte == quote {
            return at + 1;
        }
    }
    text.len()
}

/// Where the parenthesis that `text` starts with closes.
fn closing_parenthesis(text: &str) -> Option<usize> {
    let mut depth = 0usize;
    let mut at = 0;
    while at < text.len() {
        match text.as_bytes()[at] {
            b'"' | b'\'' | b'`' => {
                at += quoted_end(&text[at..]);
                continue;
            }
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(at);
                }
            }
            _ => {}
        }
        at += 1;
    }
    None
}

fn window_seconds(window: &str) -> Option<f64> {
    let mut seconds = 0.0;
    let mut rest = window.trim();
    while !rest.is_empty() {
        let digits = rest.find(|c: char| !c.is_ascii_digit())?;
        let count: f64 = rest[..digits].parse().ok()?;
        rest = &rest[digits..];
        let letters = rest
            .find(|c: char| !c.is_ascii_alphabetic())
            .unwrap_or(rest.len());
        seconds += count
            * match &rest[..letters] {
                "ms" => 0.001,
                "s" => 1.0,
                "m" => 60.0,
                "h" => 3600.0,
                "d" => 86400.0,
                "w" => 604800.0,
                "y" => 31536000.0,
                _ => return None,
            };
        rest = &rest[letters..];
    }
    (seconds > 0.0).then_some(seconds)
}

fn extrapolated(function: &str, argument: &str) -> Result<String, String> {
    let unsupported = || {
        format!("PromQL's {function} is written out only over a plain selector with a fixed window, not {function}({argument})")
    };
    let (selector, window) = argument
        .trim()
        .strip_suffix(']')
        .and_then(|argument| argument.rsplit_once('['))
        .filter(|(selector, _)| is_bare_selector(selector))
        .ok_or_else(unsupported)?;
    let seconds = window_seconds(window).ok_or_else(unsupported)?;
    let over = format!("({}[{}])", selector.trim(), window.trim());
    let increase = format!("increase_prometheus{over}");
    let first_time = format!("tfirst_over_time{over}");
    let last_time = format!("tlast_over_time{over}");
    let count = format!("count_over_time{over}");
    let sampled = format!("({last_time} - {first_time})");
    let interval = format!("({sampled} / ({count} - 1))");
    // `or` in what follows, not `default`: a comparison drops the series it is false for, and `default` does not bring a
    // series back that is missing on its left.
    //
    // To each edge of the window: all of it when the nearest sample is within
    // 1.1 sample intervals, else half an interval.
    let to_edge =
        |distance: String| format!("(({distance} < 1.1 * {interval}) or ({interval} / 2))");
    let to_start = to_edge(format!("({first_time} - (time() - {seconds}))"));
    let to_end = to_edge(format!("(time() - {last_time})"));
    // A counter was not below zero: no further back than where it would be 0.
    let first = format!("first_over_time{over}");
    let to_zero =
        format!("(({sampled} * {first} / {increase}) if ({increase} > 0) if ({first} >= 0))");
    let to_start = format!("((({to_start} <= {to_zero}) or {to_zero}) or {to_start})");
    let change = format!("({increase} * ({sampled} + {to_start} + {to_end}) / {sampled})");
    Ok(if function == "rate" {
        format!("(({change} / {seconds}) if ({count} >= 2))")
    } else {
        format!("({change} if ({count} >= 2))")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_rate_and_increase_calls_change() {
        for text in [
            r#"topk(10, sum by (rate, job) (irate(m{rate="rate(x[5m])"}[5m])))"#,
            "quantile_over_time(0.99, request_rate[5m])",
            "increase_total",
        ] {
            assert_eq!(with_promql_rates(text).unwrap(), text);
        }
        let text = with_promql_rates(r#"sum by (job) (rate (m{a=")"}[1m30s])) / 2"#).unwrap();
        assert!(text.starts_with("sum by (job) (((("), "{text}");
        assert!(text.ends_with(" / 2"), "{text}");
        assert!(
            text.contains(r#"increase_prometheus(m{a=")"}[1m30s])"#),
            "{text}"
        );
        assert!(text.contains("/ 90)"), "{text}");
        let increase = with_promql_rates("increase(m[5m])").unwrap();
        assert!(!increase.contains("/ 300)"), "{increase}");
    }

    #[test]
    fn a_rate_it_cannot_write_out_is_an_error() {
        for text in [
            "rate(m[5m:1m])",
            "rate(m[5m] offset 1h)",
            "increase(sum(m)[5m:])",
            "rate(m[5m)",
            "rate(m)",
        ] {
            assert!(with_promql_rates(text).is_err(), "{text}");
        }
    }
}
