use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=Cargo.toml");
    println!(
        "cargo:rustc-env=ASAPBENCH_HARNESS_VERSION={}",
        harness_version()
    );
    if std::env::var_os("CARGO_FEATURE_PLANEVAL").is_none() {
        return;
    }
    let manifest = std::fs::read_to_string("Cargo.toml").expect("reading Cargo.toml");
    let rev = manifest
        .lines()
        .find(|line| line.starts_with("asap-planner "))
        .and_then(|line| line.split("rev = \"").nth(1))
        .and_then(|rest| rest.split('"').next())
        .expect("asap-planner is pinned to a rev in Cargo.toml");
    println!("cargo:rustc-env=ASAP_PLANNER_REV={rev}");
}

fn harness_version() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .map(Path::to_path_buf);
    match workspace.and_then(|workspace| commit(&workspace)) {
        Some(commit) => format!("{version}+{commit}"),
        None => version.to_string(),
    }
}

fn commit(workspace: &Path) -> Option<String> {
    let commit = git(workspace, &["rev-parse", "--verify", "HEAD"])?
        .trim()
        .to_string();
    let manifest = std::fs::read_to_string(workspace.join("Cargo.toml")).ok()?;
    let mut sources = workspace_members(&manifest);
    sources.extend(["Cargo.toml", "Cargo.lock", "rust-toolchain.toml"].map(String::from));
    let in_sources = |command: &[&'static str]| {
        let mut args: Vec<&str> = command.to_vec();
        args.extend(sources.iter().map(String::as_str));
        git(workspace, &args)
    };
    let tracked = in_sources(&["ls-files", "-z", "--"])?;
    let mut watched: Vec<PathBuf> = tracked
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(|path| workspace.join(path))
        .collect();
    if watched.is_empty() {
        return None;
    }
    let mut git_files = vec!["HEAD".to_string(), "logs/HEAD".into(), "packed-refs".into()];
    git_files.extend(git(workspace, &["symbolic-ref", "-q", "HEAD"]).map(|r| r.trim().into()));
    for file in &git_files {
        if let Some(path) = git(workspace, &["rev-parse", "--git-path", file]) {
            watched.push(workspace.join(path.trim()));
        }
    }
    for path in watched.iter().filter(|path| path.exists()) {
        println!("cargo:rerun-if-changed={}", path.display());
    }
    let changes = in_sources(&[
        "--no-optional-locks",
        "status",
        "--porcelain",
        "--untracked-files=no",
        "--",
    ])?;
    Some(if changes.trim().is_empty() {
        commit
    } else {
        format!("{commit}-dirty")
    })
}

fn workspace_members(manifest: &str) -> Vec<String> {
    manifest
        .split_once("members = [")
        .and_then(|(_, rest)| rest.split_once(']'))
        .map(|(list, _)| {
            list.split(',')
                .map(|member| member.trim().trim_matches('"').to_string())
                .filter(|member| !member.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn git(workspace: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(workspace)
        .args(args)
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}
