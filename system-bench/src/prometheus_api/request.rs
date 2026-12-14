use std::collections::BTreeMap;
use std::sync::Arc;

use aqpbm_core::harness::engine::{QueryLanguage, Request, RequestError, RequestSender, Response};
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

pub fn parse_response(status: u16, text: &str) -> Result<Response, RequestError> {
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

pub fn send(
    agent: &ureq::Agent,
    base: &str,
    request: &Request,
    languages: &[QueryLanguage],
    parameters: &[(&str, &str)],
) -> Result<Response, RequestError> {
    let text = pick_text(request, languages)?;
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
    match call.call() {
        Ok(response) => {
            let status = response.status();
            let mut text = String::new();
            std::io::Read::read_to_string(&mut response.into_reader(), &mut text)
                .map_err(|error| failure(Some(status), format!("reading the answer: {error}")))?;
            parse_response(status, &text)
        }
        Err(ureq::Error::Status(status, response)) => {
            let text = response.into_string().unwrap_or_default();
            match parse_response(status, &text) {
                Ok(_) => Err(failure(Some(status), text)),
                Err(error) => Err(error),
            }
        }
        Err(error) => Err(failure(None, error.to_string())),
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
