//! An equivalent-only plan must translate (the capability README's
//! rule). Every planner-written plan of a public synthetic workload under
//! `fixtures/plans/public/` translates, and the equivalent-only ones with no
//! substitution. A query-time node several readers share is recomputed per
//! reader (`SharingLost`); that changes cost, not answers, so it is no
//! substitution.
//!
//! The committed plans are the showcase shapes plus, per engine, a cover
//! of every node shape that planning all 206 public PromQL workloads with
//! that engine's two files produces (see `fixtures/plans/REV`).

mod common;

use system_bench::engines_external::{clickhouse, victoriametrics, Substitution};

/// `(workload, variant)` of every committed public plan, in name order.
fn public_plans() -> Vec<(String, String)> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/plans/public");
    let mut plans: Vec<(String, String)> = std::fs::read_dir(dir)
        .expect("public plans")
        .map(|entry| {
            let name = entry.unwrap().file_name().into_string().unwrap();
            let stem = name.strip_suffix(".plan.json").expect("a plan file");
            let (workload, variant) = ["clickhouse", "victoriametrics"]
                .iter()
                .find_map(|engine| {
                    let (workload, variant) = stem.split_once(&format!(".{engine}."))?;
                    Some((workload.to_string(), format!("{engine}.{variant}")))
                })
                .expect("<workload>.<engine>.<variant>");
            (workload, variant)
        })
        .collect();
    plans.sort();
    plans
}

#[test]
fn public_plans_translate() {
    let plans = public_plans();
    // ClickHouse: 26 equivalent-only plans and 19 with substitutes;
    // VictoriaMetrics: 14 equivalent-only, 25 with substitutes and two
    // planned with window chains excluded (a test capability file).
    let count = |engine: &str| plans.iter().filter(|(_, v)| v.starts_with(engine)).count();
    assert_eq!(count("clickhouse."), 45, "{plans:?}");
    assert_eq!(count("victoriametrics."), 41, "{plans:?}");
    // VictoriaMetrics stores a stream output at its flush time in whole
    // seconds, so 1 s windows cannot be told apart; the capability file
    // cannot say so (the planner has no window-width restriction), so these
    // plans are refused, as the README states.
    let expected_refusals = [
        "mixed-08 victoriametrics.with-substitutes: node 34: no translation for window width 1000 ms is below 2 s",
        "mixed-09 victoriametrics.with-substitutes: node 34: no translation for window width 1000 ms is below 2 s",
    ];
    let mut failures = Vec::new();
    for (workload, variant) in &plans {
        let plan = common::public_fixture(workload, variant);
        let translated: Result<(Vec<Substitution>, usize), _> =
            if variant.starts_with("clickhouse.") {
                clickhouse::translate(&plan).map(|d| (d.substitutions, d.queries.len()))
            } else {
                victoriametrics::translate(&plan).map(|d| (d.substitutions, d.queries.len()))
            };
        match translated {
            Err(error) => failures.push(format!("{workload} {variant}: {error}")),
            Ok((substitutions, queries)) => {
                if variant.ends_with(".equivalent-only") && !substitutions.is_empty() {
                    failures.push(format!(
                        "{workload} {variant}: substitutions {substitutions:?}"
                    ));
                }
                assert_eq!(queries, plan.roots.len());
            }
        }
    }
    assert_eq!(failures, expected_refusals, "{failures:#?}");
}

/// Every plan of a run directory that `scripts/plan-suite.sh` wrote
/// translates (`#[ignore]`: set `AQPBM_RUN_DIR` to the run directory; run
/// with `--nocapture` for one line per plan): the ClickHouse and
/// VictoriaMetrics capability variants with their engine's translator,
/// `asap.exact` with ClickHouse's (the exact plans ClickHouse also runs).
/// A plan of a variant whose `variant.json` allows no substitution must
/// have none (the harness refuses such a cell). A variant's
/// `<w>.no-plan.json` (the planner selected no plan) is listed, not failed.
#[test]
#[ignore = "needs a run directory (AQPBM_RUN_DIR)"]
fn run_directory_plans_translate() {
    let run = std::path::PathBuf::from(std::env::var("AQPBM_RUN_DIR").expect("AQPBM_RUN_DIR"));
    let mut failures = Vec::new();
    let mut variants: Vec<_> = std::fs::read_dir(run.join("plans"))
        .expect("plans/")
        .map(|entry| entry.unwrap().path())
        .collect();
    variants.sort();
    for dir in variants {
        let variant = dir.file_name().unwrap().to_string_lossy().to_string();
        let clickhouse = variant.starts_with("clickhouse.") || variant == "asap.exact";
        if !clickhouse && !variant.starts_with("victoriametrics.") {
            continue;
        }
        let substitutions_allowed = std::fs::read_to_string(dir.join("variant.json"))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|record| record["substitutions_allowed"].as_bool())
            .unwrap_or(!variant.ends_with(".equivalent-only"));
        let mut files: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        files.sort();
        for path in files {
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            if let Some(workload) = name.strip_suffix(".no-plan.json") {
                let reason = std::fs::read_to_string(&path).unwrap();
                println!("{workload} {variant}: no plan {}", reason.trim());
                continue;
            }
            let Some(workload) = name.strip_suffix(".plan.json") else {
                continue;
            };
            let translated = system_bench::engines_external::plan_file::PlanFile::from_json(
                &std::fs::read_to_string(&path).unwrap(),
            )
            .and_then(|plan| {
                if clickhouse {
                    clickhouse::translate(&plan)
                        .map(|d| (d.substitutions, d.stored_tables.len(), d.queries.len()))
                } else {
                    victoriametrics::translate(&plan).map(|d| {
                        (
                            d.substitutions,
                            d.stream_aggregations.len(),
                            d.queries.len(),
                        )
                    })
                }
            });
            match translated {
                Err(error) => {
                    println!("{workload} {variant}: refused: {error}");
                    failures.push(format!("{workload} {variant}: {error}"));
                }
                Ok((substitutions, stored, queries)) => {
                    println!(
                        "{workload} {variant}: translates ({queries} queries, {stored} stored, \
                         {} substitutions)",
                        substitutions.len()
                    );
                    if !substitutions_allowed && !substitutions.is_empty() {
                        println!("{workload} {variant}: substitutions not allowed");
                        failures.push(format!("{workload} {variant}: {substitutions:?}"));
                    }
                }
            }
        }
    }
    assert!(failures.is_empty(), "{failures:#?}");
}
