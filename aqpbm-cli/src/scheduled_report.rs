//! `scheduled-summary.md` and its tables as CSV files: what each system of a
//! scheduled comparison used, in absolute numbers, and, apart from that, what
//! planning cost once.

use std::fmt::Write;
use std::path::Path;

use anyhow::{Context, Result};
use aqpbm_core::harness::scheduled_run::ScheduledSummary;
use serde::{Deserialize, Serialize};

use crate::planning_cost::PlanningCost;

/// The disk use of one component of a system, as its recipe's storage verb
/// reports it. `None`: not known.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentStorage {
    pub component: String,
    /// Bytes read from the disk that holds the data, since the start.
    pub disk_read_bytes: Option<u64>,
    /// Bytes written to that disk, from the start through the end of the run.
    pub disk_written_bytes: Option<u64>,
    /// Disk space of the data directory after a clean stop.
    pub stored_bytes: Option<u64>,
}

/// One arm on one workload.
pub struct ArmResult {
    pub workload: String,
    pub system: String,
    /// The `flags` of its system file, among them how long it waits for late
    /// samples.
    pub server_flags: Vec<String>,
    /// `None` when the arm did not run.
    pub summary: Option<ScheduledSummary>,
    /// `None` when its system cannot measure it.
    pub storage: Option<Vec<ComponentStorage>>,
    /// `None` when no command made its plan.
    pub planning: Option<PlanningCost>,
}

const NOT_MEASURED: &str = "not measured";

fn mebibytes(bytes: Option<u64>) -> String {
    bytes.map_or(NOT_MEASURED.into(), |bytes| {
        format!("{:.2}", bytes as f64 / (1u64 << 20) as f64)
    })
}

fn number(value: Option<f64>, digits: usize) -> String {
    value.map_or(NOT_MEASURED.into(), |value| format!("{value:.digits$}"))
}

fn samples_written(summary: &ScheduledSummary) -> u64 {
    summary.writes_before_first_request.samples + summary.writes_after_first_request.samples
}

fn bits_per_sample(stored_bytes: Option<u64>, samples: u64) -> Option<f64> {
    stored_bytes
        .filter(|_| samples > 0)
        .map(|bytes| bytes as f64 * 8.0 / samples as f64)
}

/// A table with the header `columns`, as Markdown or CSV.
struct Table {
    title: &'static str,
    note: &'static str,
    columns: &'static [&'static str],
    rows: Vec<Vec<String>>,
}

impl Table {
    fn markdown(&self) -> String {
        let mut text = format!(
            "## {}\n\n{}\n\n| {} |\n|{}\n",
            self.title,
            self.note,
            self.columns.join(" | "),
            "---|".repeat(self.columns.len())
        );
        for row in &self.rows {
            let _ = writeln!(text, "| {} |", row.join(" | "));
        }
        text
    }

    fn csv(&self) -> Result<Vec<u8>> {
        let mut out = csv::Writer::from_writer(Vec::new());
        out.write_record(self.columns)?;
        for row in &self.rows {
            out.write_record(row.iter().map(|cell| {
                if cell == NOT_MEASURED {
                    ""
                } else {
                    cell.as_str()
                }
            }))?;
        }
        Ok(out.into_inner()?)
    }
}

fn runs_table(arms: &[ArmResult]) -> Table {
    let rows = arms
        .iter()
        .filter_map(|arm| Some((arm, arm.summary.as_ref()?)))
        .map(|(arm, summary)| {
            vec![
                arm.workload.clone(),
                arm.system.clone(),
                summary.requests.to_string(),
                summary.answered.to_string(),
                summary.answered_before_data_written.to_string(),
                samples_written(summary).to_string(),
                number(summary.server_cpu_ns_whole_run.map(|ns| ns as f64 / 1e9), 2),
                mebibytes(
                    summary
                        .server_memory_after
                        .map(|memory| memory.current_bytes),
                ),
                if arm.server_flags.is_empty() {
                    "none".into()
                } else {
                    arm.server_flags.join(" ")
                },
            ]
        })
        .collect();
    Table {
        title: "Runs",
        note: "An answer before its data was written may lack the newest samples. From the truth it is left out of the errors; from another system it is compared like the rest. CPU is of the whole run. Memory is the server's at the end, page cache included. The server flags are those of the system file; they say how long a system waits for late samples, or hides the newest ones, and whether it keeps the answers of earlier queries.",
        columns: &[
            "workload",
            "system",
            "requests",
            "answered",
            "answered before its data was written",
            "samples written",
            "server CPU (s)",
            "server memory at the end (MiB)",
            "server flags",
        ],
        rows,
    }
}

fn storage_table(arms: &[ArmResult]) -> Table {
    let mut rows = Vec::new();
    for arm in arms {
        let Some(summary) = &arm.summary else {
            continue;
        };
        let unknown = [ComponentStorage {
            component: "server".into(),
            disk_read_bytes: None,
            disk_written_bytes: None,
            stored_bytes: None,
        }];
        for storage in arm.storage.as_deref().unwrap_or(&unknown) {
            rows.push(vec![
                arm.workload.clone(),
                arm.system.clone(),
                storage.component.clone(),
                mebibytes(storage.disk_read_bytes),
                mebibytes(storage.disk_written_bytes),
                mebibytes(storage.stored_bytes),
                number(
                    bits_per_sample(storage.stored_bytes, samples_written(summary)),
                    3,
                ),
            ]);
        }
    }
    Table {
        title: "Storage per component",
        note: "Disk reads and writes are from the start through the end of the run, with data still in memory pages written out first. What a system writes only while it stops, such as caches, is in the stored size alone. The stored size is the disk space of the data directory after a clean stop. Bits per sample divide it by the samples the benchmark wrote, whether the component keeps samples or summaries of them. A database may merge its files at any time, so the stored size differs between equal runs: state it from several.",
        columns: &[
            "workload",
            "system",
            "component",
            "disk read (MiB)",
            "disk written (MiB)",
            "stored (MiB)",
            "stored bits per written sample",
        ],
        rows,
    }
}

/// Each repeating query's answers that arrived before its next refresh.
fn on_time_table(arms: &[ArmResult]) -> Table {
    let mut rows = Vec::new();
    for arm in arms {
        let Some(summary) = &arm.summary else {
            continue;
        };
        for query in &summary.on_time_by_query {
            rows.push(vec![
                arm.workload.clone(),
                arm.system.clone(),
                summary.settings.users.to_string(),
                query.query.clone(),
                number(Some(query.period_wall_ms), 0),
                query.requests.to_string(),
                query.on_time.to_string(),
                format!(
                    "{:.2}",
                    100.0 * query.on_time as f64 / query.requests.max(1) as f64
                ),
                query.answered_late.to_string(),
                query.not_answered.to_string(),
            ]);
        }
    }
    Table {
        title: "Answers on time",
        note: "An answer is on time when it arrives before the same user refreshes the query again, counted from when the request was due. The refresh period is the schedule's, divided by the speed. The server flags under Runs say how long each system waits for late samples.",
        columns: &[
            "workload",
            "system",
            "users",
            "query",
            "refresh period (ms)",
            "requests",
            "on time",
            "on time (%)",
            "late",
            "not answered",
        ],
        rows,
    }
}

fn flame_graphs_table(arms: &[ArmResult]) -> Table {
    let mut rows = Vec::new();
    for arm in arms {
        let Some(run) = &arm.summary else {
            continue;
        };
        let errors = run.flame_graph_errors.iter();
        let errors = errors.map(|error| format!("not drawn: {}", error.replace('\n', " ")));
        for file in run.flame_graph_files.iter().cloned().chain(errors) {
            rows.push(vec![arm.workload.clone(), arm.system.clone(), file]);
        }
    }
    Table {
        title: "Flame graphs",
        note: "The servers were profiled while requests were sent, which costs CPU time: do not compare this run's numbers.",
        columns: &["workload", "system", "file in the system's results"],
        rows,
    }
}

fn planning_table(arms: &[ArmResult]) -> Table {
    let rows = arms
        .iter()
        .filter_map(|arm| Some((arm, arm.planning.as_ref()?)))
        .map(|(arm, planning)| {
            vec![
                arm.workload.clone(),
                arm.system.clone(),
                number(Some(planning.wall_seconds), 3),
                number(planning.cpu_seconds, 3),
                mebibytes(planning.peak_memory_bytes),
            ]
        })
        .collect();
    Table {
        title: "Planning, once per workload",
        note: "Not part of the runs above.",
        columns: &[
            "workload",
            "system",
            "planning time (s)",
            "planning CPU (s)",
            "planning peak memory (MiB)",
        ],
        rows,
    }
}

/// Writes `scheduled-summary.md`, and each of its tables as
/// `scheduled-<name>.csv`, into the run directory.
pub fn write_scheduled_report(run: &Path, arms: &[ArmResult]) -> Result<()> {
    let tables = [
        ("runs", runs_table(arms)),
        ("on-time", on_time_table(arms)),
        ("storage", storage_table(arms)),
        ("planning", planning_table(arms)),
        ("flame-graphs", flame_graphs_table(arms)),
    ];
    let mut markdown = Vec::new();
    for (name, table) in &tables {
        if table.rows.is_empty() {
            continue;
        }
        let path = run.join(format!("scheduled-{name}.csv"));
        std::fs::write(&path, table.csv()?)
            .with_context(|| format!("writing {}", path.display()))?;
        markdown.push(table.markdown());
    }
    let path = run.join("scheduled-summary.md");
    std::fs::write(&path, markdown.join("\n"))
        .with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use aqpbm_core::harness::schedule::ScheduledRunSettings;

    fn summary(samples: u64) -> ScheduledSummary {
        serde_json::from_value(serde_json::json!({
            "engine": "e", "workload": "w", "arm": "a",
            "settings": ScheduledRunSettings::default(),
            "data_after_ms": 0, "data_through_ms": 1, "data_first_ms": null,
            "requests": 4, "answered": 3, "failed": 1, "window_before_data": 0,
            "core_busy": 0, "idle_checks": 0, "idle_checks_busy": 0, "samples_not_written": 0,
            "writes_before_first_request": {"writes": 1, "samples": samples / 2, "wall_ns": 1},
            "writes_after_first_request": {"writes": 1, "samples": samples - samples / 2, "wall_ns": 1},
            "on_time_by_query": [{"query": "q", "period_wall_ms": 1000.0, "requests": 4,
                "on_time": 2, "answered_late": 1, "not_answered": 1}],
            "by_class_and_kind": [], "server_cpu_ns_whole_run": 2_500_000_000u64,
            "wall_seconds": 1.0, "requests_file": "", "writes_file": ""
        }))
        .unwrap()
    }

    fn arm(system: &str, storage: Option<Vec<ComponentStorage>>, planning: bool) -> ArmResult {
        ArmResult {
            workload: "w".into(),
            system: system.into(),
            server_flags: vec!["--wait=0".into()],
            summary: Some(summary(1_000_000)),
            storage,
            planning: planning.then_some(PlanningCost {
                wall_seconds: 1.25,
                cpu_seconds: Some(1.0),
                peak_memory_bytes: Some(3 << 20),
            }),
        }
    }

    #[test]
    fn storage_is_per_component_in_bits_per_written_sample_and_unknown_is_not_zero() {
        let component = |name: &str, stored: u64| ComponentStorage {
            component: name.into(),
            disk_read_bytes: None,
            disk_written_bytes: Some(2 << 20),
            stored_bytes: Some(stored),
        };
        let arms = [
            arm(
                "one/a",
                Some(vec![component("store", 1_000_000), component("index", 0)]),
                false,
            ),
            arm("two/a", None, false),
        ];
        let rows = storage_table(&arms).rows;
        assert_eq!(
            rows[0],
            ["w", "one/a", "store", NOT_MEASURED, "2.00", "0.95", "8.000"]
        );
        assert_eq!(
            rows[1][2..],
            ["index", NOT_MEASURED, "2.00", "0.00", "0.000"]
        );
        assert_eq!(rows[2][3..], [NOT_MEASURED; 4]);
        let csv = String::from_utf8(storage_table(&arms).csv().unwrap()).unwrap();
        assert!(csv.contains("w,one/a,store,,2.00,0.95,8.000\n"), "{csv}");
    }

    #[test]
    fn answers_on_time_are_a_share_of_every_request_of_the_query() {
        assert_eq!(
            on_time_table(&[arm("one/a", None, false)]).rows,
            [["w", "one/a", "1", "q", "1000", "4", "2", "50.00", "1", "1"]]
        );
    }

    #[test]
    fn planning_has_a_table_of_its_own_with_only_the_arms_a_command_planned() {
        let directory =
            std::env::temp_dir().join(format!("asapbench-report-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();
        write_scheduled_report(
            &directory,
            &[arm("one/a", None, true), arm("two/a", None, false)],
        )
        .unwrap();
        let text = std::fs::read_to_string(directory.join("scheduled-summary.md")).unwrap();
        let (runs, planning) = text.split_once("## Planning").unwrap();
        assert!(
            runs.contains("| w | two/a | 4 | 3 | 0 | 1000000 | 2.50 |"),
            "{runs}"
        );
        assert!(runs.contains(" | --wait=0 |\n"), "{runs}");
        assert!(!runs.contains("1.250"), "{runs}");
        assert!(
            planning.contains("| w | one/a | 1.250 | 1.000 | 3.00 |"),
            "{planning}"
        );
        assert!(!planning.contains("two/a"), "{planning}");
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
