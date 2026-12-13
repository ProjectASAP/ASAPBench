#![cfg(feature = "import")]

use std::path::{Path, PathBuf};

use aqpbm_core::harness::engine::{DataFile, DataFileFormat};
use aqpbm_core::harness::prepared_data::{PrepareOptions, PreparedSet};

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/victoriametrics-export")
}

fn read(file: &str) -> (PreparedSet, Vec<(String, i64, f64)>) {
    let prepared = std::env::temp_dir().join(format!(
        "victoriametrics-export-{file}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&prepared);
    let options = PrepareOptions {
        block_samples: 16,
        sort_buffer_samples: 25,
        parallel_files: 1,
    };
    let files = [DataFile {
        format: DataFileFormat::VictoriaMetricsJsonLines,
        path: file.into(),
        region: None,
        sha256: None,
    }];
    let set = PreparedSet::prepare(&files, &fixtures(), &prepared, &options).unwrap();
    let samples = set
        .cursor(i64::MIN, i64::MAX)
        .unwrap()
        .take_through(i64::MAX, usize::MAX)
        .unwrap()
        .into_iter()
        .map(|s| {
            (
                s.labels
                    .get("instance")
                    .or(s.labels.get("zone"))
                    .cloned()
                    .unwrap_or_default(),
                s.ts_ms,
                s.value,
            )
        })
        .collect();
    (set, samples)
}

#[test]
fn reads_a_victoriametrics_export_split_over_lines_and_gzipped_alike() {
    let (split, split_samples) = read("export-split.jsonl");
    let (gzipped, gzipped_samples) = read("export.jsonl.gz");
    assert_eq!(split.files[0].manifest.lines, 9);
    assert_eq!(gzipped.files[0].manifest.lines, 3);
    assert_eq!(split.samples(), 60);
    assert!(split_samples.windows(2).all(|pair| pair[0].1 <= pair[1].1));
    let sorted = |samples: &[(String, i64, f64)]| {
        let mut samples = samples.to_vec();
        samples.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
        samples
    };
    assert_eq!(sorted(&split_samples), sorted(&gzipped_samples));
    let b: Vec<f64> = split_samples
        .iter()
        .filter(|s| s.0 == "b:9100")
        .map(|s| s.2)
        .collect();
    assert_eq!(b, (0..20).map(|i| 3.0 * i as f64).collect::<Vec<_>>());
    assert_eq!(
        split_samples.iter().find(|s| s.0 == "a:9100").map(|s| s.1),
        Some(1_700_000_000_000)
    );
    assert!(split_samples.iter().any(|s| s.1 % 1000 != 0));
    let site = split.files[0]
        .series
        .iter()
        .find_map(|series| series.labels.get("site").cloned());
    assert_eq!(site.as_deref(), Some("sé\"1"));
    let facts = split.metric_facts(None).unwrap();
    let names: Vec<_> = facts
        .metrics
        .iter()
        .map(|m| (m.name.as_str(), m.series, m.samples, m.non_negative))
        .collect();
    assert_eq!(
        names,
        vec![
            ("fixture_requests_total", 2, 40, true),
            ("fixture_temperature", 1, 20, true)
        ]
    );
}
