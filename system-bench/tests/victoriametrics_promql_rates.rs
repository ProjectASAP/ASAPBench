//! The written-out `rate` and `increase` of `victoriametrics_promql_rates` on
//! a real server, against Prometheus' formula computed here. Set
//! `AQPBM_VICTORIAMETRICS_URL` to a VictoriaMetrics server, e.g. one started
//! with `asapbench system-bench start systems/victoriametrics.yaml`, and run with
//! `--ignored`.

use std::collections::BTreeMap;

use serde_json::Value;
use system_bench::engines_external::victoriametrics_promql_rates::with_promql_rates;

const END_S: i64 = 1_700_000_100;
const WINDOW_S: i64 = 60;

/// (seconds before the end of the window, value)
type Samples = &'static [(i64, f64)];

/// All in one selector, because a series can only get lost next to another.
const SERIES: &[(&str, Samples)] = &[
    (
        "rising",
        &[
            (55, 100.0),
            (45, 103.0),
            (35, 104.0),
            (25, 109.0),
            (15, 110.0),
            (5, 120.0),
        ],
    ),
    (
        "flat",
        &[
            (55, 5.0),
            (45, 5.0),
            (35, 5.0),
            (25, 5.0),
            (15, 5.0),
            (5, 5.0),
        ],
    ),
    (
        "flat at zero",
        &[
            (55, 0.0),
            (45, 0.0),
            (35, 0.0),
            (25, 0.0),
            (15, 0.0),
            (5, 0.0),
        ],
    ),
    (
        "from below zero",
        &[
            (55, -4.0),
            (45, -2.0),
            (35, 1.0),
            (25, 2.0),
            (15, 6.0),
            (5, 7.0),
        ],
    ),
    (
        "reset",
        &[
            (55, 10.0),
            (45, 20.0),
            (35, 5.0),
            (25, 15.0),
            (15, 16.0),
            (5, 18.0),
        ],
    ),
    (
        "only a reset to zero",
        &[
            (55, 7.0),
            (45, 7.0),
            (35, 7.0),
            (25, 0.0),
            (15, 0.0),
            (5, 0.0),
        ],
    ),
    (
        "near zero at the start",
        &[
            (55, 1.0),
            (45, 30.0),
            (35, 60.0),
            (25, 90.0),
            (15, 120.0),
            (5, 150.0),
        ],
    ),
    ("starts late", &[(25, 50.0), (15, 51.0), (5, 53.0)]),
    ("ends early", &[(55, 50.0), (45, 51.0), (35, 53.0)]),
    ("starts late and flat", &[(25, 9.0), (15, 9.0), (5, 9.0)]),
    ("one sample", &[(5, 9.0)]),
];

/// `extrapolatedRate` of Prometheus 3 for `increase`.
fn increase(samples: Samples) -> Option<f64> {
    let (first, last) = (samples.first()?, samples.last()?);
    if samples.len() < 2 {
        return None;
    }
    let resets: f64 = samples
        .windows(2)
        .filter(|pair| pair[1].1 < pair[0].1)
        .map(|pair| pair[0].1)
        .sum();
    let change = last.1 - first.1 + resets;
    let sampled = (first.0 - last.0) as f64;
    let interval = sampled / (samples.len() - 1) as f64;
    let to_edge = |distance: f64| {
        if distance >= 1.1 * interval {
            interval / 2.0
        } else {
            distance
        }
    };
    let mut to_start = to_edge((WINDOW_S - first.0) as f64);
    if change > 0.0 && first.1 >= 0.0 {
        to_start = to_start.min(sampled * first.1 / change);
    }
    Some(change * (sampled + to_start + to_edge(last.0 as f64)) / sampled)
}

#[test]
#[ignore = "needs a VictoriaMetrics server (AQPBM_VICTORIAMETRICS_URL)"]
fn each_series_of_a_selector_gets_prometheus_value() {
    let url = std::env::var("AQPBM_VICTORIAMETRICS_URL").expect("AQPBM_VICTORIAMETRICS_URL");
    let agent = ureq::agent();
    let metric = format!("promql_rates_{}", std::process::id());
    let mut lines = String::new();
    for (name, samples) in SERIES {
        for (before_s, value) in *samples {
            let at_ms = (END_S - before_s) * 1000;
            lines.push_str(&format!("{metric}{{case=\"{name}\"}} {value} {at_ms}\n"));
        }
    }
    agent
        .post(&format!("{url}/api/v1/import/prometheus"))
        .send_string(&lines)
        .unwrap();
    agent
        .get(&format!("{url}/internal/force_flush"))
        .call()
        .unwrap();
    for (function, divisor) in [("increase", 1.0), ("rate", WINDOW_S as f64)] {
        let query = with_promql_rates(&format!("{function}({metric}[{WINDOW_S}s])")).unwrap();
        let body = agent
            .post(&format!("{url}/api/v1/query"))
            .send_form(&[
                ("query", query.as_str()),
                ("time", &END_S.to_string()),
                ("nocache", "1"),
            ])
            .unwrap()
            .into_string()
            .unwrap();
        let body: Value = serde_json::from_str(&body).unwrap();
        let answers: BTreeMap<&str, f64> = body["data"]["result"]
            .as_array()
            .unwrap()
            .iter()
            .map(|series| {
                let value = series["value"][1].as_str().unwrap();
                (
                    series["metric"]["case"].as_str().unwrap(),
                    value.parse().unwrap(),
                )
            })
            .collect();
        let expected: BTreeMap<&str, f64> = SERIES
            .iter()
            .filter_map(|(name, samples)| Some((*name, increase(samples)? / divisor)))
            .collect();
        assert_eq!(
            answers.keys().collect::<Vec<_>>(),
            expected.keys().collect::<Vec<_>>(),
            "{function}"
        );
        for (name, expected) in expected {
            let answer = answers[name];
            assert!(
                (answer - expected).abs() <= 1e-9 * expected.abs().max(1.0),
                "{function} of {name}: {answer}, Prometheus: {expected}"
            );
        }
    }
}
