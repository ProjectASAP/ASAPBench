use std::collections::BTreeMap;
use std::sync::Arc;

use aqpbm_core::harness::engine::{
    QueryLanguage, Request, RequestError, RequestExchange, RequestSender, Response,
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
                    outcome: parse_response(status, &text),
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
            Response::Scalar { value: "7".into() }
        );
        assert_eq!(
            exchange.transferred_bytes,
            Some(TransferredBytes {
                sent_bytes: target.len() as u64,
                received_bytes: body.len() as u64
            })
        );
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
