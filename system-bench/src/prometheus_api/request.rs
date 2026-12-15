use std::collections::BTreeMap;
use std::sync::Arc;

use aqpbm_core::harness::engine::{
    QueryLanguage, Request, RequestAnswer, RequestError, RequestExchange, RequestSender, Response,
    TransferredBytes,
};
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::Value;

use super::query::seconds_text;

fn step_text(ms: u64) -> String {
    format!("{}ms", ms)
}

fn failure(status: Option<u16>, message: impl Into<String>) -> RequestError {
    RequestError {
        status,
        message: message.into(),
    }
}

fn labels_of(value: &Value) -> Result<BTreeMap<String, String>, RequestError> {
    serde_json::from_value(value.clone()).map_err(|error| failure(None, format!("labels: {error}")))
}

fn text_value(value: &Value) -> Result<String, RequestError> {
    value
        .as_str()
        .map(str::to_string)
        .ok_or_else(|| failure(None, format!("a sample value is not a string: {value}")))
}

fn time_ms(value: &Value) -> Result<i64, RequestError> {
    value
        .as_f64()
        .map(|seconds| (seconds * 1000.0).round() as i64)
        .ok_or_else(|| failure(None, format!("a sample time is not a number: {value}")))
}

#[derive(Deserialize)]
struct SuccessBody<'a> {
    status: &'a str,
    #[serde(borrow)]
    data: &'a RawValue,
}

#[derive(Deserialize)]
struct SeriesData<'a> {
    #[serde(rename = "resultType")]
    result_type: &'a str,
    #[serde(borrow)]
    result: &'a RawValue,
}

#[derive(Deserialize)]
struct VectorSample {
    metric: BTreeMap<String, String>,
    value: (f64, String),
}

#[derive(Deserialize)]
struct MatrixSeries {
    metric: BTreeMap<String, String>,
    values: Vec<(f64, String)>,
}

fn parse_series(text: &str) -> Option<Response> {
    let body: SuccessBody = serde_json::from_str(text).ok()?;
    if body.status != "success" {
        return None;
    }
    let data: SeriesData = serde_json::from_str(body.data.get()).ok()?;
    match data.result_type {
        "vector" => {
            let samples: Vec<VectorSample> = serde_json::from_str(data.result.get()).ok()?;
            Some(Response::Vector {
                series: samples
                    .into_iter()
                    .map(|sample| (sample.metric, sample.value.1))
                    .collect(),
            })
        }
        "matrix" => {
            let series: Vec<MatrixSeries> = serde_json::from_str(data.result.get()).ok()?;
            Some(Response::Matrix {
                series: series
                    .into_iter()
                    .map(|series| {
                        let points = series
                            .values
                            .into_iter()
                            .map(|(seconds, value)| ((seconds * 1000.0).round() as i64, value))
                            .collect();
                        (series.metric, points)
                    })
                    .collect(),
            })
        }
        _ => None,
    }
}

const SPECIAL_BYTE: [bool; 256] = {
    let mut special = [false; 256];
    let mut byte = 0;
    while byte < 0x20 {
        special[byte] = true;
        byte += 1;
    }
    special[b'"' as usize] = true;
    special[b'\\' as usize] = true;
    special
};

const EVERY_BYTE: u64 = 0x0101_0101_0101_0101;
const HIGH_BITS: u64 = 0x8080_8080_8080_8080;

fn special_bytes_in(word: u64) -> u64 {
    let control = word.wrapping_sub(EVERY_BYTE * 0x20) & !word;
    let quote = word ^ (EVERY_BYTE * b'"' as u64);
    let quote = quote.wrapping_sub(EVERY_BYTE) & !quote;
    let backslash = word ^ (EVERY_BYTE * b'\\' as u64);
    let backslash = backslash.wrapping_sub(EVERY_BYTE) & !backslash;
    (control | quote | backslash) & HIGH_BITS
}

fn string_end(bytes: &[u8], mut at: usize) -> Option<(usize, bool)> {
    let mut escaped = false;
    loop {
        let found = loop {
            match bytes.get(at..at + 8) {
                Some(chunk) => {
                    let special = special_bytes_in(u64::from_le_bytes(chunk.try_into().ok()?));
                    if special != 0 {
                        at += (special.trailing_zeros() >> 3) as usize;
                        break bytes[at];
                    }
                    at += 8;
                }
                None => {
                    while !SPECIAL_BYTE[*bytes.get(at)? as usize] {
                        at += 1;
                    }
                    break bytes[at];
                }
            }
        };
        match found {
            b'"' => return Some((at, escaped)),
            b'\\' => {
                escaped = true;
                at += 2;
            }
            _ => return None,
        }
    }
}

fn milliseconds_at(bytes: &[u8], mut at: usize) -> Option<(i64, usize)> {
    let negative = bytes.get(at) == Some(&b'-');
    if negative {
        at += 1;
    }
    let whole_start = at;
    let mut whole: i64 = 0;
    while let Some(digit) = bytes.get(at).filter(|byte| byte.is_ascii_digit()) {
        whole = whole * 10 + (digit - b'0') as i64;
        at += 1;
        if at - whole_start > 12 {
            return None;
        }
    }
    let digits = at - whole_start;
    if digits == 0 || (digits > 1 && bytes[whole_start] == b'0') {
        return None;
    }
    let mut milliseconds = whole * 1000;
    if bytes.get(at) == Some(&b'.') {
        at += 1;
        let fraction_start = at;
        let mut fraction: i64 = 0;
        while let Some(digit) = bytes.get(at).filter(|byte| byte.is_ascii_digit()) {
            fraction = fraction * 10 + (digit - b'0') as i64;
            at += 1;
            if at - fraction_start > 3 {
                return None;
            }
        }
        milliseconds += match at - fraction_start {
            1 => fraction * 100,
            2 => fraction * 10,
            3 => fraction,
            _ => return None,
        };
    }
    Some((
        if negative {
            -milliseconds
        } else {
            milliseconds
        },
        at,
    ))
}

fn push_string(
    body: &str,
    out: &mut Vec<u8>,
    start: usize,
    end: usize,
    escaped: bool,
) -> Option<()> {
    if escaped {
        let text: String = serde_json::from_str(&body[start..end]).ok()?;
        serde_json::to_writer(&mut *out, &text).ok()?;
    } else {
        out.extend_from_slice(&body.as_bytes()[start..end]);
    }
    Some(())
}

type LabelSpans = ((usize, usize), (usize, usize, bool));

fn push_sorted_labels(body: &str, start: usize, end: usize, out: &mut Vec<u8>) -> Option<()> {
    let bytes = body.as_bytes();
    let mut labels: Vec<LabelSpans> = Vec::new();
    let mut at = start + 1;
    if bytes[at] != b'}' {
        loop {
            let (name_end, _) = string_end(bytes, at + 1)?;
            let (value_end, value_escaped) = string_end(bytes, name_end + 3)?;
            labels.push((
                (at, name_end + 1),
                (name_end + 2, value_end + 1, value_escaped),
            ));
            at = value_end + 1;
            if bytes[at] == b'}' {
                break;
            }
            at += 1;
        }
    }
    if at + 1 != end {
        return None;
    }
    let name = |span: &(usize, usize)| &bytes[span.0 + 1..span.1 - 1];
    labels.sort_by(|a, b| name(&a.0).cmp(name(&b.0)));
    if labels
        .windows(2)
        .any(|pair| name(&pair[0].0) == name(&pair[1].0))
    {
        return None;
    }
    out.push(b'{');
    for (position, (name_span, (value_start, value_end, value_escaped))) in
        labels.iter().enumerate()
    {
        if position > 0 {
            out.push(b',');
        }
        out.extend_from_slice(&bytes[name_span.0..name_span.1]);
        out.push(b':');
        push_string(body, out, *value_start, *value_end, *value_escaped)?;
    }
    out.push(b'}');
    Some(())
}

fn write_recorded_series(body: &str, out: &mut Vec<u8>) -> Option<()> {
    let bytes = body.as_bytes();
    let mut at = 0usize;
    let eat = |at: &mut usize, literal: &[u8]| -> bool {
        if bytes.get(*at..*at + literal.len()) == Some(literal) {
            *at += literal.len();
            true
        } else {
            false
        }
    };
    if !eat(&mut at, br#"{"status":"success","#) {
        return None;
    }
    let _ = eat(&mut at, br#""isPartial":false,"#) || eat(&mut at, br#""isPartial":true,"#);
    if !eat(&mut at, br#""data":{"resultType":""#) {
        return None;
    }
    let vector = if eat(&mut at, br#"vector","result":["#) {
        out.extend_from_slice(br#"{"type":"vector","series":["#);
        true
    } else if eat(&mut at, br#"matrix","result":["#) {
        out.extend_from_slice(br#"{"type":"matrix","series":["#);
        false
    } else {
        return None;
    };
    if !eat(&mut at, b"]") {
        loop {
            if !eat(&mut at, br#"{"metric":{"#) {
                return None;
            }
            let labels_start = at - 1;
            let mut in_order = true;
            if !eat(&mut at, b"}") {
                let mut previous: Option<&[u8]> = None;
                loop {
                    if bytes.get(at) != Some(&b'"') {
                        return None;
                    }
                    let (name_end, name_escaped) = string_end(bytes, at + 1)?;
                    if name_escaped
                        || bytes.get(name_end + 1) != Some(&b':')
                        || bytes.get(name_end + 2) != Some(&b'"')
                    {
                        return None;
                    }
                    let (value_end, value_escaped) = string_end(bytes, name_end + 3)?;
                    let name = &bytes[at + 1..name_end];
                    in_order &= !value_escaped && previous.is_none_or(|previous| previous < name);
                    previous = Some(name);
                    at = value_end + 1;
                    match bytes.get(at) {
                        Some(b',') => at += 1,
                        Some(b'}') => {
                            at += 1;
                            break;
                        }
                        _ => return None,
                    }
                }
            }
            out.push(b'[');
            if in_order {
                out.extend_from_slice(&bytes[labels_start..at]);
            } else {
                push_sorted_labels(body, labels_start, at, out)?;
            }
            if vector {
                if !eat(&mut at, br#","value":["#) {
                    return None;
                }
                let comma = milliseconds_at(bytes, at)?.1;
                if bytes.get(comma) != Some(&b',') || bytes.get(comma + 1) != Some(&b'"') {
                    return None;
                }
                let (value_end, value_escaped) = string_end(bytes, comma + 2)?;
                at = value_end + 1;
                if !eat(&mut at, b"]}") {
                    return None;
                }
                out.push(b',');
                push_string(body, out, comma + 1, value_end + 1, value_escaped)?;
                out.push(b']');
            } else {
                if !eat(&mut at, br#","values":["#) {
                    return None;
                }
                out.extend_from_slice(b",[");
                if !eat(&mut at, b"]") {
                    loop {
                        if !eat(&mut at, b"[") {
                            return None;
                        }
                        let (milliseconds, comma) = milliseconds_at(bytes, at)?;
                        if bytes.get(comma) != Some(&b',') || bytes.get(comma + 1) != Some(&b'"') {
                            return None;
                        }
                        let (value_end, value_escaped) = string_end(bytes, comma + 2)?;
                        if bytes.get(value_end + 1) != Some(&b']') {
                            return None;
                        }
                        at = value_end + 2;
                        out.push(b'[');
                        std::io::Write::write_fmt(out, format_args!("{milliseconds},")).ok()?;
                        push_string(body, out, comma + 1, value_end + 1, value_escaped)?;
                        out.push(b']');
                        match bytes.get(at) {
                            Some(b',') => {
                                at += 1;
                                out.push(b',');
                            }
                            Some(b']') => {
                                at += 1;
                                break;
                            }
                            _ => return None,
                        }
                    }
                }
                if !eat(&mut at, b"}") {
                    return None;
                }
                out.extend_from_slice(b"]]");
            }
            match bytes.get(at) {
                Some(b',') => {
                    at += 1;
                    out.push(b',');
                }
                Some(b']') => {
                    at += 1;
                    break;
                }
                _ => return None,
            }
        }
    }
    out.extend_from_slice(b"]}");
    if !eat(&mut at, b"}") {
        return None;
    }
    let rest = &body[at..];
    if rest == "}" {
        return Some(());
    }
    let others = rest.strip_prefix(',')?;
    let fields: BTreeMap<String, serde::de::IgnoredAny> =
        serde_json::from_str(&format!("{{{others}")).ok()?;
    (!fields.contains_key("status") && !fields.contains_key("data")).then_some(())
}

pub fn recorded_series(body: &str) -> Option<String> {
    let mut out = Vec::with_capacity(body.len() + body.len() / 8 + 64);
    write_recorded_series(body, &mut out)?;
    String::from_utf8(out).ok()
}

pub fn parse_response(status: u16, text: &str) -> Result<Response, RequestError> {
    match parse_series(text) {
        Some(response) => Ok(response),
        None => parse_any_response(status, text),
    }
}

fn parse_any_response(status: u16, text: &str) -> Result<Response, RequestError> {
    let body: Value = serde_json::from_str(text).map_err(|error| {
        let shown: String = text.chars().take(500).collect();
        failure(Some(status), format!("{error}: {shown}"))
    })?;
    if body["status"] != "success" {
        let message = body["error"]
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| body.to_string());
        return Err(failure(Some(status), message));
    }
    let data = &body["data"];
    if let Some(values) = data.as_array() {
        return Ok(Response::Strings {
            values: values
                .iter()
                .map(|value| {
                    value
                        .as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| value.to_string())
                })
                .collect(),
        });
    }
    match data["resultType"].as_str() {
        Some("vector") => Ok(Response::Vector {
            series: data["result"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|sample| {
                    Ok((
                        labels_of(&sample["metric"])?,
                        text_value(&sample["value"][1])?,
                    ))
                })
                .collect::<Result<_, RequestError>>()?,
        }),
        Some("matrix") => Ok(Response::Matrix {
            series: data["result"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|series| {
                    let points = series["values"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|point| Ok((time_ms(&point[0])?, text_value(&point[1])?)))
                        .collect::<Result<_, RequestError>>()?;
                    Ok((labels_of(&series["metric"])?, points))
                })
                .collect::<Result<_, RequestError>>()?,
        }),
        Some("scalar") => Ok(Response::Scalar {
            value: text_value(&data["result"][1])?,
        }),
        Some("string") => Ok(Response::String {
            value: text_value(&data["result"][1])?,
        }),
        other => Err(failure(
            Some(status),
            format!("unknown result type {other:?}"),
        )),
    }
}

pub fn pick_text<'a>(
    request: &'a Request,
    languages: &[QueryLanguage],
) -> Result<Option<&'a str>, RequestError> {
    let texts = request.texts();
    if texts.is_empty() {
        return Ok(None);
    }
    languages
        .iter()
        .find_map(|language| texts.iter().find(|text| text.language == *language))
        .map(|text| Some(text.text.as_str()))
        .ok_or_else(|| {
            failure(
                None,
                format!(
                    "no text in a language this engine reads ({})",
                    languages
                        .iter()
                        .map(|l| format!("{l:?}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            )
        })
}

pub fn request_target_bytes(url: &str) -> u64 {
    url.split_once("://")
        .map_or(url, |(_, rest)| {
            rest.find('/').map_or("", |path| &rest[path..])
        })
        .len() as u64
}

pub fn send(
    agent: &ureq::Agent,
    base: &str,
    request: &Request,
    languages: &[QueryLanguage],
    parameters: &[(&str, &str)],
) -> RequestExchange {
    let text = match pick_text(request, languages) {
        Ok(text) => text,
        Err(error) => return RequestExchange::without_byte_counts(Err(error)),
    };
    let mut call = match request {
        Request::Instant {
            time_ms, step_ms, ..
        } => {
            let mut call = agent
                .get(&format!("{base}/api/v1/query"))
                .query("query", text.unwrap_or_default())
                .query("time", &seconds_text(*time_ms));
            if let Some(step) = step_ms {
                call = call.query("step", &step_text(*step));
            }
            call
        }
        Request::Range {
            start_ms,
            end_ms,
            step_ms,
            ..
        } => agent
            .get(&format!("{base}/api/v1/query_range"))
            .query("query", text.unwrap_or_default())
            .query("start", &seconds_text(*start_ms))
            .query("end", &seconds_text(*end_ms))
            .query("step", &step_text(*step_ms)),
        Request::Labels {
            matchers,
            start_ms,
            end_ms,
        } => {
            let mut call = agent
                .get(&format!("{base}/api/v1/labels"))
                .query("start", &seconds_text(*start_ms))
                .query("end", &seconds_text(*end_ms));
            for matcher in matchers.iter() {
                call = call.query("match[]", matcher);
            }
            call
        }
        Request::LabelValues {
            label,
            matchers,
            start_ms,
            end_ms,
            limit,
        } => {
            let mut call = agent
                .get(&format!("{base}/api/v1/label/{label}/values"))
                .query("start", &seconds_text(*start_ms))
                .query("end", &seconds_text(*end_ms));
            for matcher in matchers.iter() {
                call = call.query("match[]", matcher);
            }
            if let Some(limit) = limit {
                call = call.query("limit", &limit.to_string());
            }
            call
        }
    };
    for (name, value) in parameters {
        call = call.query(name, value);
    }
    let sent_bytes = request_target_bytes(call.url());
    let counted = |received_bytes: usize| {
        Some(TransferredBytes {
            sent_bytes,
            received_bytes: received_bytes as u64,
        })
    };
    match call.call() {
        Ok(response) => {
            let status = response.status();
            let mut text = String::new();
            let read = std::io::Read::read_to_string(&mut response.into_reader(), &mut text);
            let answer_read_at = Some(std::time::Instant::now());
            match read {
                Ok(_) => RequestExchange {
                    outcome: match recorded_series(&text) {
                        Some(recorded) => Ok(RequestAnswer::Recorded(recorded)),
                        None => parse_response(status, &text).map(RequestAnswer::Parsed),
                    },
                    transferred_bytes: counted(text.len()),
                    answer_read_at,
                },
                Err(error) => RequestExchange {
                    outcome: Err(failure(
                        Some(status),
                        format!("reading the answer: {error}"),
                    )),
                    transferred_bytes: counted(text.len()),
                    answer_read_at,
                },
            }
        }
        Err(ureq::Error::Status(status, response)) => {
            let text = response.into_string().unwrap_or_default();
            let answer_read_at = Some(std::time::Instant::now());
            let outcome = match parse_response(status, &text) {
                Ok(_) => Err(failure(Some(status), text.clone())),
                Err(error) => Err(error),
            };
            RequestExchange {
                outcome,
                transferred_bytes: counted(text.len()),
                answer_read_at,
            }
        }
        Err(error) => RequestExchange {
            outcome: Err(failure(None, error.to_string())),
            transferred_bytes: None,
            answer_read_at: None,
        },
    }
}

pub fn sender(
    agent: ureq::Agent,
    base: String,
    languages: Vec<QueryLanguage>,
    parameters: Vec<(String, String)>,
) -> RequestSender {
    Arc::new(move |request: &Request| {
        let pairs: Vec<(&str, &str)> = parameters
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect();
        send(&agent, &base, request, &languages, &pairs)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_request_target_is_the_path_and_query_without_scheme_and_host() {
        assert_eq!(
            request_target_bytes("http://10.0.0.1:8481/select/0/prometheus/api/v1/query?query=up"),
            "/select/0/prometheus/api/v1/query?query=up".len() as u64
        );
        assert_eq!(request_target_bytes("http://10.0.0.1:8428"), 0);
    }

    #[test]
    fn a_request_counts_its_target_sent_and_its_answer_body_received() {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let body = r#"{"status":"success","data":{"resultType":"scalar","result":[3,"7"]}}"#;
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut header = String::new();
            while reader.read_line(&mut header).unwrap() > 0 && header.trim() != "" {
                header.clear();
            }
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            request_line
        });
        let request = Request::Instant {
            texts: Arc::from(vec![aqpbm_core::harness::engine::QueryText {
                language: QueryLanguage::PromQl,
                text: "up".into(),
                dialect: None,
            }]),
            time_ms: 3000,
            step_ms: None,
        };
        let agent = ureq::AgentBuilder::new().build();
        let before = std::time::Instant::now();
        let exchange = send(&agent, &base, &request, &[QueryLanguage::PromQl], &[]);
        let after = std::time::Instant::now();
        let request_line = served.join().unwrap();
        let read_at = exchange.answer_read_at.unwrap();
        assert!(before <= read_at && read_at <= after);
        let target = request_line.split_whitespace().nth(1).unwrap();
        assert_eq!(
            exchange.outcome.unwrap(),
            RequestAnswer::Parsed(Response::Scalar { value: "7".into() })
        );
        assert_eq!(
            exchange.transferred_bytes,
            Some(TransferredBytes {
                sent_bytes: target.len() as u64,
                received_bytes: body.len() as u64
            })
        );
    }

    fn as_recorded(body: &str) -> String {
        serde_json::to_string(&parse_any_response(200, body).unwrap()).unwrap()
    }

    #[test]
    fn series_answers_are_written_as_recorded_without_parsing() {
        for body in [
            r#"{"status":"success","isPartial":false,"data":{"resultType":"vector","result":[{"metric":{"__name__":"m","job":"a"},"value":[1700000000.25,"1.5"]},{"metric":{},"value":[2,"NaN"]}]},"stats":{"seriesFetched":"2","executionTimeMsec":1}}"#,
            r#"{"status":"success","data":{"resultType":"vector","result":[{"metric":{"job":"a","Zone":"z","__name__":"m"},"value":[1.5,"+Inf"]}]}}"#,
            r#"{"status":"success","data":{"resultType":"vector","result":[{"metric":{"job":"a\"b\u00e9\\c","k":"\u0001<"},"value":[-0.25,"x\ty"]}]}}"#,
            r#"{"status":"success","data":{"resultType":"matrix","result":[{"metric":{"job":"a"},"values":[[1.5,"1"],[2,"2"],[-0.004,"3"],[1700000000.123,"4"],[0.07,"5"]]},{"metric":{"b":"2","a":"1"},"values":[]}]}}"#,
            r#"{"status":"success","data":{"resultType":"matrix","result":[]}}"#,
            r#"{"status":"success","isPartial":true,"data":{"resultType":"vector","result":[]}}"#,
            "{\"status\":\"success\",\"data\":{\"resultType\":\"vector\",\"result\":[{\"metric\":{\"job\":\"\u{e9}t\u{e9}\"},\"value\":[3,\"1e300\"]}]}}",
        ] {
            assert_eq!(recorded_series(body), Some(as_recorded(body)), "{body}");
        }
    }

    #[test]
    fn answers_the_scanner_does_not_take_are_left_to_the_parser() {
        for body in [
            r#"{"status":"success","data":{"resultType":"vector","result":[{"metric":{"jo\u0062":"a"},"value":[1,"1"]}]}}"#,
            r#"{"status":"success","data":{"resultType":"vector","result":[{"metric":{"job":"a","job":"b"},"value":[1,"1"]}]}}"#,
            r#"{"status":"success","data":{"resultType":"matrix","result":[{"metric":{},"values":[[1.0005,"1"]]}]}}"#,
            r#"{"status":"success","data":{"resultType":"matrix","result":[{"metric":{},"values":[[1e3,"1"]]}]}}"#,
            r#"{"status":"success","data":{"resultType":"vector","result":[{"value":[1,"1"],"metric":{}}]}}"#,
            r#"{"status": "success","data":{"resultType":"vector","result":[]}}"#,
            r#"{"status":"success","data":{"resultType":"scalar","result":[3,"7"]}}"#,
            r#"{"status":"success","data":["job"]}"#,
            r#"{"status":"success","data":{"resultType":"vector","result":[]},"data":1}"#,
            r#"{"status":"error","errorType":"422","error":"too many points"}"#,
            r#"{"status":"success","data":{"resultType":"vector","result":[]}"#,
        ] {
            assert_eq!(recorded_series(body), None, "{body}");
        }
    }

    #[test]
    fn vector_and_matrix_answers_read_the_same_as_through_a_json_value() {
        for body in [
            r#"{"status":"success","data":{"resultType":"vector","result":[{"metric":{"__name__":"m","job":"a\"b\u00e9"},"value":[1700000000.25,"1.5"]},{"metric":{},"value":[2,"NaN"]}]},"stats":{"seriesFetched":"2"}}"#,
            r#"{"status":"success","isPartial":false,"data":{"resultType":"matrix","result":[{"metric":{"job":"a"},"values":[[1.0005,"1"],[2.5,"+Inf"]]},{"metric":{"job":"b"},"values":[]}]}}"#,
            r#"{"status":"success","data":{"resultType":"vector","result":[]}}"#,
        ] {
            let fast = parse_series(body).expect("read without a JSON value");
            assert_eq!(fast, parse_any_response(200, body).unwrap(), "{body}");
            assert_eq!(parse_response(200, body).unwrap(), fast);
        }
    }

    #[test]
    fn answers_of_another_shape_are_read_as_before() {
        for body in [
            r#"{"status":"success","data":{"resultType":"vector","result":[{"metric":{"job":1},"value":[2,"1"]}]}}"#,
            r#"{"status":"success","data":{"resultType":"vector","result":[{"metric":{},"value":["x","1"]}]}}"#,
            r#"{"status":"success","data":{"resultType":"matrix","result":[{"metric":{}}]}}"#,
            r#"{"status":"error","errorType":"422","error":"too many points"}"#,
            r#"{"status":"success","data":["job"]}"#,
            "not json",
        ] {
            assert!(parse_series(body).is_none(), "{body}");
            assert_eq!(
                parse_response(422, body),
                parse_any_response(422, body),
                "{body}"
            );
        }
    }

    #[test]
    fn parses_each_result_type() {
        let vector = r#"{"status":"success","data":{"resultType":"vector","result":[{"metric":{"job":"a"},"value":[10.5,"NaN"]}]}}"#;
        assert_eq!(
            parse_response(200, vector).unwrap(),
            Response::Vector {
                series: vec![(
                    BTreeMap::from([("job".to_string(), "a".to_string())]),
                    "NaN".to_string()
                )]
            }
        );
        let matrix = r#"{"status":"success","data":{"resultType":"matrix","result":[{"metric":{},"values":[[1.001,"1"],[2,"+Inf"]]}]}}"#;
        assert_eq!(
            parse_response(200, matrix).unwrap(),
            Response::Matrix {
                series: vec![(
                    BTreeMap::new(),
                    vec![(1001, "1".to_string()), (2000, "+Inf".to_string())]
                )]
            }
        );
        let scalar = r#"{"status":"success","data":{"resultType":"scalar","result":[3,"7"]}}"#;
        assert_eq!(
            parse_response(200, scalar).unwrap(),
            Response::Scalar { value: "7".into() }
        );
        let string = r#"{"status":"success","data":{"resultType":"string","result":[3,"abc"]}}"#;
        assert_eq!(
            parse_response(200, string).unwrap(),
            Response::String {
                value: "abc".into()
            }
        );
        let strings = r#"{"status":"success","data":["job","__name__"]}"#;
        assert_eq!(
            parse_response(200, strings).unwrap(),
            Response::Strings {
                values: vec!["job".into(), "__name__".into()]
            }
        );
        let refused =
            r#"{"status":"error","errorType":"422","error":"cannot select more than 10 series"}"#;
        assert_eq!(
            parse_response(422, refused).unwrap_err(),
            RequestError {
                status: Some(422),
                message: "cannot select more than 10 series".into()
            }
        );
    }
}
