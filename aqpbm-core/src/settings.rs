use std::collections::BTreeMap;
use std::sync::{Mutex, RwLock};
use std::time::Duration;

use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Area {
    Sketch,
    System,
}

pub type SettingValues = BTreeMap<String, Value>;

#[derive(Debug, Clone, PartialEq)]
pub struct SettingDescription {
    pub name: &'static str,
    pub area: Area,
    pub default: Value,
    pub meaning: &'static str,
}

pub trait SettingValue: Sized {
    fn read(text: &str) -> Result<Self, String>;
    fn json(&self) -> Value;
}

macro_rules! number {
    ($($kind:ty),+) => {$(
        impl SettingValue for $kind {
            fn read(text: &str) -> Result<Self, String> {
                text.trim().parse().map_err(|error| format!("{text:?}: {error}"))
            }
            fn json(&self) -> Value {
                Value::from(*self)
            }
        }
    )+};
}
number!(u32, u64, usize, i32, i64);

impl SettingValue for f64 {
    fn read(text: &str) -> Result<Self, String> {
        match text.trim().parse::<f64>() {
            Ok(value) if value.is_finite() => Ok(value),
            Ok(value) => Err(format!("{value} is not finite")),
            Err(error) => Err(format!("{text:?}: {error}")),
        }
    }
    fn json(&self) -> Value {
        Value::from(*self)
    }
}

impl SettingValue for String {
    fn read(text: &str) -> Result<Self, String> {
        Ok(text.to_string())
    }
    fn json(&self) -> Value {
        Value::from(self.as_str())
    }
}

impl<T: SettingValue> SettingValue for Vec<T> {
    fn read(text: &str) -> Result<Self, String> {
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        text.split(',').map(T::read).collect()
    }
    fn json(&self) -> Value {
        Value::Array(self.iter().map(T::json).collect())
    }
}

macro_rules! settings {
    ($($name:ident: $kind:ty = $default:expr, $area:ident, $valid:expr, $needs:literal, $meaning:literal;)+) => {
        #[derive(Debug, Clone, PartialEq)]
        pub struct Settings {
            $(pub $name: $kind,)+
        }

        impl Default for Settings {
            fn default() -> Self {
                Settings { $($name: $default,)+ }
            }
        }

        impl Settings {
            pub fn set(&mut self, name: &str, text: &str) -> Result<(), String> {
                match name {
                    $(stringify!($name) => {
                        let value = <$kind as SettingValue>::read(text)
                            .map_err(|error| format!("benchmark setting {name}: {error}"))?;
                        let valid: fn(&$kind) -> bool = $valid;
                        if !valid(&value) {
                            return Err(format!(
                                "benchmark setting {name}: must be {}, not {text}", $needs
                            ));
                        }
                        self.$name = value;
                        Ok(())
                    })+
                    _ => Err(format!(
                        "no benchmark setting {name}; asapbench benchmark-settings lists them"
                    )),
                }
            }

            pub fn values(&self, area: Area) -> SettingValues {
                let mut values = SettingValues::new();
                $(if area == Area::$area {
                    values.insert(stringify!($name).to_string(), self.$name.json());
                })+
                values
            }
        }

        pub fn descriptions() -> Vec<SettingDescription> {
            let defaults = Settings::default();
            vec![$(SettingDescription {
                name: stringify!($name),
                area: Area::$area,
                default: defaults.$name.json(),
                meaning: $meaning,
            },)+]
        }
    };
}

fn fractions(values: &[f64]) -> bool {
    values.iter().all(|value| (0.0..=1.0).contains(value))
}

settings! {
    quantile_grid_points: usize = 101, Sketch, |n| *n >= 2, "at least 2",
        "how many evenly spaced quantiles from 0 to 1 a quantile sketch is scored at";
    cumulative_distribution_grid_points: usize = 99, Sketch, |n| *n >= 1, "at least 1",
        "how many of each group's own quantiles a grouped cumulative distribution is scored at";
    membership_member_probes: usize = 10_000, Sketch, |n| *n >= 1, "at least 1",
        "the most inserted keys a membership sketch is asked about";
    membership_non_member_probes: usize = 100_000, Sketch, |n| *n >= 1, "at least 1",
        "how many keys that were not inserted a membership sketch is asked about";
    top_k_reported: Vec<usize> = vec![1, 10, 100, 1000], Sketch,
        |ks| !ks.is_empty() && ks[0] > 0 && ks.windows(2).all(|pair| pair[0] < pair[1]),
        "increasing positive counts",
        "the counts of most frequent keys over which the error of a frequency sketch is reported";
    cardinality_query_repeats: usize = 4096, Sketch, |n| *n >= 1, "at least 1",
        "how many times one timed pass asks a cardinality sketch its question";
    keyed_query_repeats: usize = 4096, Sketch, |n| *n >= 1, "at least 1",
        "how many times one timed pass asks a sketch of the keyed statistics its question";
    top_k_query_repeats: usize = 1024, Sketch, |n| *n >= 1, "at least 1",
        "how many times one timed pass asks a top-k sketch its question";

    ssh_connect_timeout_seconds: u64 = 5, System, |n| *n >= 1, "at least 1",
        "how long an SSH connection that reads a server's CPU and memory may take to open";
    ssh_server_alive_interval_seconds: u64 = 5, System, |n| *n >= 1, "at least 1",
        "how often that SSH connection checks that the server still answers";
    ssh_control_persist_seconds: u64 = 60, System, |n| *n >= 1, "at least 1",
        "how long that SSH connection stays open after its last use";
    ssh_start_connect_timeout_seconds: u64 = 10, System, |n| *n >= 1, "at least 1",
        "how long the SSH connection that starts, restarts or stops a system may take to open";
    process_memory_sample_interval_ms: u64 = 10, System, |n| *n >= 1, "at least 1",
        "one-shot queries: how often memory is read during a run to find its peak";
    idle_check_window_ms: u64 = 100, System, |n| *n >= 10, "at least 10",
        "how long the CPU cores are watched to decide whether they are idle; the kernel counts in steps of 10 ms, so a short window reads coarsely";
    sampled_memory_margin: f64 = 0.05, System, |x| *x >= 0.0, "at least 0",
        "a sampled memory peak above the process's own reported peak by more than this fraction replaces it";

    cpu_record_interval_ms: u64 = 1000, System, |n| *n >= 10, "at least 10",
        "scheduled queries with several senders: how often the server's CPU and network totals are recorded";
    unpaced_requests_ahead_per_sender: usize = 256, System, |n| *n >= 1, "at least 1",
        "scheduled queries without a speed: how many requests per sender may be sent before their results are recorded";
    queued_requests_per_sender: usize = 4, System, |n| *n >= 1, "at least 1",
        "scheduled queries: how many due requests per sender may wait for a free sender";
    empty_write_interval_ms: u64 = 1000, System, |n| *n >= 1, "at least 1",
        "scheduled queries: how often a write without samples tells the system that time has passed";
    schedule_longest_sleep_ms: u64 = 100, System, |n| *n >= 1, "at least 1",
        "scheduled queries: the longest the request dispatcher sleeps before it checks for a stop";
    schedule_poll_interval_ms: u64 = 20, System, |n| *n >= 1, "at least 1",
        "scheduled queries: how often the writer and the result collector look for work";
    unpaced_poll_interval_ms: u64 = 1, System, |n| *n >= 1, "at least 1",
        "scheduled queries without a speed: how often the dispatcher checks whether results were recorded";
    max_schedule_requests: usize = 100_000_000, System, |n| *n >= 1, "at least 1",
        "the most requests a schedule file may expand to";

    result_compression_level: i32 = 3, System, |n| (1..=22).contains(n), "from 1 to 22",
        "the zstd level of the per-request result files";
    result_compression_threads: u32 = 4, System, |_| true, "a count",
        "how many threads compress the per-request result files; 0 compresses in the writing thread";
    prepared_data_compression_level: i32 = 1, System, |n| (1..=22).contains(n), "from 1 to 22",
        "the zstd level of prepared data";
    file_buffer_bytes: usize = 1 << 20, System, |n| *n >= 1, "at least 1",
        "how many bytes of a result or prepared data file are gathered per read or write";
    data_file_read_buffer_bytes: usize = 8 << 20, System, |n| *n >= 1, "at least 1",
        "how many bytes of an imported data file are read at once";
    comparison_read_buffer_bytes: usize = 16 << 20, System, |n| *n >= 1, "at least 1",
        "compare-scheduled: how many bytes of a request file are read at once";

    comparison_threads: usize = 0, System, |_| true, "a count",
        "compare-scheduled: how many threads compare answers; 0 uses every CPU";
    comparison_batch_bytes: usize = 8 << 20, System, |n| *n >= 1, "at least 1",
        "compare-scheduled: how many bytes of requests are handed to a thread at once, at most";
    comparison_batch_lines: usize = 1024, System, |n| *n >= 1, "at least 1",
        "compare-scheduled: how many requests are handed to a thread at once, at most";
    comparison_batches_ahead: usize = 4, System, |n| *n >= 1, "at least 1",
        "compare-scheduled: how many batches of each file are read before they are needed";
    comparison_queue_per_thread: usize = 2, System, |n| *n >= 1, "at least 1",
        "compare-scheduled: how many batches per thread may wait to be compared or collected";
    error_percentile_accuracy: f64 = 0.001, System, |x| *x > 0.0 && *x < 1.0, "between 0 and 1",
        "compare-scheduled: the relative accuracy of the reported error percentiles";
    additional_percentiles: Vec<f64> = Vec::new(), System, |values| fractions(values),
        "fractions from 0 to 1",
        "percentiles reported beside the fixed ones for request latency, answer error, CPU and memory over time and visibility delay, for example 0.95,0.999";
    limit_error_texts: Vec<String> = [
            "-search.max", "maxQueryDuration", "too many", "cannot select more than", "exceeds",
            "limit", "timeout",
        ].map(String::from).to_vec(), System, |texts| texts.iter().all(|text| !text.is_empty()),
        "texts that are not empty",
        "compare-scheduled: a failed request whose error contains one of these counts as stopped by a limit of the system";

    write_batches_ahead: usize = 8, System, |n| *n >= 1, "at least 1",
        "write throughput: how many requests are prepared before each writer needs them";
    write_longest_sleep_ms: u64 = 20, System, |n| *n >= 1, "at least 1",
        "write throughput: the longest a writer sleeps before it checks for a stop";

    fit_residual_tolerance: f64 = 0.10, System, |x| *x > 0.0, "above 0",
        "a fitted cost further than this fraction from its measurement is flagged";
    gate_max_cost_ratio: f64 = 1.05, System, |x| *x > 0.0, "above 0",
        "the gate: the selected arm may cost at most this many times the exact arm";

    write_request_samples: usize = 10_000, System, |n| *n >= 1, "at least 1",
        "Remote Write: the most samples in one request";
    replay_request_span_ms: i64 = 1000, System, |n| *n >= 1, "at least 1",
        "Remote Write at a speed: the longest time span of the samples in one request";
    busy_retry_limit_seconds: u64 = 60, System, |_| true, "a count",
        "Remote Write: how long a request answered busy (429 or 503) is sent again";
    busy_retry_interval_ms: u64 = 10, System, |n| *n >= 1, "at least 1",
        "Remote Write: how long to wait before sending it again";
    connect_timeout_seconds: u64 = 5, System, |n| *n >= 1, "at least 1",
        "how long a connection to a system may take to open";
    statement_timeout_margin_seconds: u64 = 5, System, |_| true, "a count",
        "ClickHouse and Druid: how much longer than the statement timeout the answer is waited for";
    idle_poll_interval_ms: u64 = 1000, System, |n| *n >= 1, "at least 1",
        "ClickHouse and Druid: how often to ask whether the server has finished its background work";
    druid_load_poll_interval_ms: u64 = 5000, System, |n| *n >= 1, "at least 1",
        "Druid: how often to ask whether a load has finished";
    ready_poll_interval_ms: u64 = 200, System, |n| *n >= 1, "at least 1",
        "how often to ask whether a restarted server answers";
    restart_ready_timeout_seconds: u64 = 120, System, |n| *n >= 1, "at least 1",
        "VictoriaMetrics and ASAPQuery-backend: how long a restarted server may take to answer";
    session_stop_timeout_seconds: u64 = 5, System, |_| true, "a count",
        "how long a command line client may take to end before it is killed";
    kept_error_output_bytes: usize = 64 << 10, System, |n| *n >= 1, "at least 1",
        "how much of a command line client's error output is kept for messages";

    victoriametrics_stored_rows_timeout_seconds: u64 = 60, System, |n| *n >= 1, "at least 1",
        "VictoriaMetrics: how long written rows may take to be stored";
    victoriametrics_stored_rows_settled_ms: u64 = 1000, System, |_| true, "a count",
        "VictoriaMetrics: how long the stored row count must stay unchanged";
    victoriametrics_stored_rows_poll_interval_ms: u64 = 10, System, |n| *n >= 1, "at least 1",
        "VictoriaMetrics: how often the stored row count is read";
    victoriametrics_reload_timeout_seconds: u64 = 10, System, |n| *n >= 1, "at least 1",
        "VictoriaMetrics: how long a reloaded stream aggregation configuration may take to apply";
    victoriametrics_poll_interval_ms: u64 = 50, System, |n| *n >= 1, "at least 1",
        "VictoriaMetrics: how often the server's metrics are read while waiting";
    victoriametrics_window_end_margin_ms: i64 = 100, System, |n| *n >= 1, "at least 1",
        "VictoriaMetrics stream aggregation: the least time data arrives before its window ends";
    victoriametrics_start_margin_ms: i64 = 2000, System, |n| *n >= 0, "at least 0",
        "VictoriaMetrics stream aggregation: the least time between loading the configuration and the first data";
}

impl Settings {
    pub fn quantile_grid(&self) -> Vec<f64> {
        let last = (self.quantile_grid_points - 1) as f64;
        (0..self.quantile_grid_points)
            .map(|point| point as f64 / last)
            .collect()
    }

    pub fn cumulative_distribution_grid(&self) -> Vec<f64> {
        let steps = (self.cumulative_distribution_grid_points + 1) as f64;
        (1..=self.cumulative_distribution_grid_points)
            .map(|point| point as f64 / steps)
            .collect()
    }
}

static CURRENT: RwLock<Option<&'static Settings>> = RwLock::new(None);
static CHOSEN: Mutex<BTreeMap<String, String>> = Mutex::new(BTreeMap::new());

pub fn settings() -> &'static Settings {
    if let Some(current) = *CURRENT.read().expect("settings lock") {
        return current;
    }
    CURRENT
        .write()
        .expect("settings lock")
        .get_or_insert_with(|| Box::leak(Box::default()))
}

pub fn choose(chosen: &BTreeMap<String, String>) -> Result<(), String> {
    let mut all = CHOSEN.lock().expect("chosen settings lock");
    let mut merged = all.clone();
    merged.extend(chosen.clone());
    let mut settings = Settings::default();
    for (name, text) in &merged {
        settings.set(name, text)?;
    }
    *CURRENT.write().expect("settings lock") = Some(Box::leak(Box::new(settings)));
    *all = merged;
    Ok(())
}

pub fn chosen() -> BTreeMap<String, String> {
    CHOSEN.lock().expect("chosen settings lock").clone()
}

pub fn milliseconds(value: u64) -> Duration {
    Duration::from_millis(value)
}

pub fn percentile_name(fraction: f64) -> String {
    let percent = format!("{:.6}", fraction * 100.0);
    format!("p{}", percent.trim_end_matches('0').trim_end_matches('.'))
}

pub fn additional_percentiles<T>(at: impl Fn(f64) -> Option<T>) -> BTreeMap<String, T> {
    settings()
        .additional_percentiles
        .iter()
        .filter_map(|&fraction| Some((percentile_name(fraction), at(fraction)?)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_setting_takes_its_text_and_refuses_what_it_cannot_use() {
        let mut settings = Settings::default();
        settings.set("top_k_reported", "5, 50").unwrap();
        settings
            .set("additional_percentiles", "0.95,0.999")
            .unwrap();
        assert_eq!(settings.top_k_reported, [5, 50]);
        for (name, text) in [
            ("top_k_reported", "50,5"),
            ("quantile_grid_points", "1"),
            ("additional_percentiles", "95"),
            ("connect_timeout_seconds", "soon"),
            ("no_such_setting", "1"),
        ] {
            assert!(settings.set(name, text).unwrap_err().contains(name));
        }
    }

    #[test]
    fn every_setting_accepts_its_own_default() {
        for described in descriptions() {
            let text = match &described.default {
                Value::Array(items) => items
                    .iter()
                    .map(|item| item.as_str().map_or(item.to_string(), String::from))
                    .collect::<Vec<_>>()
                    .join(","),
                value => value.to_string(),
            };
            let mut settings = Settings::default();
            settings.set(described.name, &text).unwrap();
            assert_eq!(settings, Settings::default(), "{}", described.name);
        }
    }

    #[test]
    fn percentiles_are_named_in_percent() {
        assert_eq!(percentile_name(0.999), "p99.9");
        assert_eq!(percentile_name(0.95), "p95");
        assert_eq!(percentile_name(1.0), "p100");
    }
}
