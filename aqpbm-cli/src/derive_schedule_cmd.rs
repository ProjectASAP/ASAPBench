use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use aqpbm_core::harness::schedule::{
    read_requests, read_schedule, ScheduleFiles, ScheduledQuery, ScheduledRequest,
};
use aqpbm_core::harness::schedule_yaml::{
    derive_query_schedule, NonRepetitiveFile, NonRepetitiveItem, Regularity,
};
use clap::Parser;
use serde_json::json;

#[derive(clap::ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegularityChoice {
    Exact,
    Tolerant,
}

#[derive(Parser, Debug)]
#[command(next_line_help = true)]
pub struct DeriveScheduleArgs {
    #[arg(long, help = "The schedule's queries file, one query per line")]
    pub queries: PathBuf,
    #[arg(long, help = "The schedule's requests file, one request per line")]
    pub requests: PathBuf,
    #[arg(
        long,
        env = "ASAP_DATASETS",
        default_value = "datasets",
        help = "Directory that --non-repetitive-file is relative to"
    )]
    pub data_root: PathBuf,
    #[arg(long, help = "Write the query schedule here, as YAML")]
    pub output: PathBuf,
    #[arg(
        long,
        help = "The name the query schedule carries; default the file name of --output without its extension"
    )]
    pub name: Option<String>,
    #[arg(
        long,
        help = "Write the requests that repeat no fixed period to this file, relative to --data-root, one per line, and name it in the query schedule; omitted lists them in the query schedule itself"
    )]
    pub non_repetitive_file: Option<String>,
    #[arg(
        long,
        value_enum,
        default_value_t = RegularityChoice::Exact,
        help = "exact: a query's requests become one repeating rule only when they expand back to exactly the same requests; tolerant: also when most gaps between them are near their median gap, which changes the requests"
    )]
    pub regular: RegularityChoice,
    #[arg(
        long,
        default_value_t = 0.9,
        help = "With --regular tolerant: the least share of a query's gaps near the median gap"
    )]
    pub regular_share: f64,
    #[arg(
        long,
        default_value_t = 1000,
        help = "With --regular tolerant: how far, in ms, a gap may be from the median gap and still count as near it"
    )]
    pub regular_tolerance_ms: i64,
}

fn read_query_lines(path: &PathBuf) -> Result<Vec<ScheduledQuery>> {
    let text =
        std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty())
        .map(|(number, line)| {
            serde_json::from_str(line)
                .with_context(|| format!("{} line {}", path.display(), number + 1))
        })
        .collect()
}

fn temporary_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    path.with_file_name(format!(".{name}.{}.partial", std::process::id()))
}

fn write_temporary(
    path: &Path,
    write: impl FnOnce(&mut BufWriter<File>) -> Result<()>,
) -> Result<PathBuf> {
    let temporary = temporary_path(path);
    let written = File::create(&temporary)
        .with_context(|| format!("creating {}", temporary.display()))
        .and_then(|file| {
            let mut out = BufWriter::new(file);
            write(&mut out)?;
            out.flush()
                .with_context(|| format!("writing {}", temporary.display()))
        });
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(temporary)
}

fn derive_and_check(args: &DeriveScheduleArgs) -> Result<serde_json::Value> {
    let original = read_schedule(
        &ScheduleFiles {
            queries: Some(args.queries.display().to_string()),
            requests: Some(args.requests.display().to_string()),
            query_schedule: None,
            filter: Default::default(),
        },
        Path::new(""),
    )?;
    let queries = read_query_lines(&args.queries)?;
    let entries = read_requests(&args.requests)?;
    let name = args.name.clone().unwrap_or_else(|| {
        args.output
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let regularity = match args.regular {
        RegularityChoice::Exact => Regularity::Exact,
        RegularityChoice::Tolerant => Regularity::Tolerant {
            share: args.regular_share,
            tolerance_ms: args.regular_tolerance_ms,
        },
    };
    let derived =
        derive_query_schedule(&name, queries, &entries, regularity).map_err(anyhow::Error::msg)?;
    let mut schedule = derived.schedule;
    let non_repetitive_requests = derived.non_repetitive.len();
    let mut renames = Vec::new();
    match &args.non_repetitive_file {
        Some(file) => {
            let path = args.data_root.join(file);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let temporary = write_temporary(&path, |out| {
                for request in &derived.non_repetitive {
                    serde_json::to_writer(&mut *out, request)?;
                    out.write_all(b"\n")?;
                }
                Ok(())
            })?;
            renames.push((temporary, path));
            schedule.non_repetitive = vec![NonRepetitiveItem::FromFile(NonRepetitiveFile {
                from_file: file.clone(),
            })];
        }
        None => {
            schedule.non_repetitive = derived
                .non_repetitive
                .into_iter()
                .map(NonRepetitiveItem::Request)
                .collect();
        }
    }
    let text = serde_norway::to_string(&schedule)?;
    let temporary = write_temporary(&args.output, |out| Ok(out.write_all(text.as_bytes())?));
    match temporary {
        Ok(temporary) => renames.push((temporary, args.output.clone())),
        Err(error) => {
            for (temporary, _) in &renames {
                let _ = std::fs::remove_file(temporary);
            }
            return Err(error);
        }
    }
    for (temporary, path) in renames {
        std::fs::rename(&temporary, &path)
            .with_context(|| format!("renaming {} to {}", temporary.display(), path.display()))?;
    }
    let expanded = read_schedule(
        &ScheduleFiles {
            queries: None,
            requests: None,
            query_schedule: Some(std::path::absolute(&args.output)?.display().to_string()),
            filter: Default::default(),
        },
        &args.data_root,
    )?;
    let same = |a: &ScheduledRequest, b: &ScheduledRequest| {
        a.index == b.index
            && a.send_ms == b.send_ms
            && a.kind == b.kind
            && a.class == b.class
            && a.query.id == b.query.id
            && a.request == b.request
    };
    let differing = original
        .iter()
        .zip(&expanded)
        .filter(|(a, b)| !same(a, b))
        .count()
        + original.len().abs_diff(expanded.len());
    Ok(json!({
        "repetitive_queries": derived.repetitive_queries,
        "repetitive_requests": expanded.len().saturating_sub(non_repetitive_requests),
        "non_repetitive_requests": non_repetitive_requests,
        "requests_before": original.len(),
        "requests_after": expanded.len(),
        "identical": differing == 0,
        "differing_requests": differing,
    }))
}

pub fn run(args: DeriveScheduleArgs) -> Result<()> {
    let report = derive_and_check(&args)?;
    println!("{}", serde_json::to_string_pretty(&report)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUERIES: &str = concat!(
        r#"{"id":"every","kind":"instant","texts":[{"language":"PromQl","text":"up"}]}"#,
        "\n",
        r#"{"id":"some","kind":"range","texts":[{"language":"PromQl","text":"rate(x[1m])"}]}"#,
        "\n"
    );

    fn scratch(name: &str, requests: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "derive-schedule-command-{name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("q.jsonl"), QUERIES).unwrap();
        std::fs::write(root.join("r.jsonl"), requests).unwrap();
        root
    }

    fn arguments(root: &Path) -> DeriveScheduleArgs {
        DeriveScheduleArgs {
            queries: root.join("q.jsonl"),
            requests: root.join("r.jsonl"),
            data_root: root.to_path_buf(),
            output: root.join("s.yaml"),
            name: None,
            non_repetitive_file: Some("more/requests.jsonl".into()),
            regular: RegularityChoice::Exact,
            regular_share: 0.9,
            regular_tolerance_ms: 1000,
        }
    }

    fn files_in(root: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn blank_lines_between_requests_still_derive_the_same_requests() {
        let mut requests = String::from("\n");
        for t in (0..6).map(|k| 1000 + k * 1000) {
            requests += &format!("{{\"send_ms\":{t},\"query\":\"every\",\"time_ms\":{t}}}\n\n");
            if t % 2000 == 0 {
                requests += &format!(
                    "{{\"send_ms\":{t},\"query\":\"some\",\"start_ms\":0,\"end_ms\":{t},\"step_ms\":100}}\n"
                );
            }
        }
        let root = scratch("blank", &requests);
        let report = derive_and_check(&arguments(&root)).unwrap();
        assert_eq!(report["identical"], true, "{report}");
        assert_eq!(report["requests_before"], 9);
        assert_eq!(
            files_in(&root),
            vec!["more", "q.jsonl", "r.jsonl", "s.yaml"]
        );
        assert_eq!(files_in(&root.join("more")), vec!["requests.jsonl"]);
    }

    #[test]
    fn invalid_requests_leave_the_outputs_untouched() {
        let unordered = concat!(
            r#"{"send_ms":2000,"query":"every","time_ms":2000}"#,
            "\n",
            r#"{"send_ms":1000,"query":"every","time_ms":1000}"#,
            "\n"
        );
        let no_step = concat!(
            r#"{"send_ms":1000,"query":"some","start_ms":0,"end_ms":1000}"#,
            "\n",
            r#"{"send_ms":2000,"query":"some","start_ms":0,"end_ms":2000}"#,
            "\n"
        );
        for (name, requests, says) in [
            ("unordered", unordered, "before the previous request"),
            ("no-step", no_step, "positive step_ms"),
        ] {
            let root = scratch(name, requests);
            std::fs::write(root.join("s.yaml"), "kept").unwrap();
            let error = derive_and_check(&arguments(&root)).unwrap_err();
            assert!(error.to_string().contains(says), "{error}");
            assert_eq!(
                std::fs::read_to_string(root.join("s.yaml")).unwrap(),
                "kept"
            );
            assert_eq!(files_in(&root), vec!["q.jsonl", "r.jsonl", "s.yaml"]);
        }
    }
}
