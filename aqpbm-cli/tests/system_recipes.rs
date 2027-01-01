#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use aqpbm_cli::system_file::SystemFile;
use aqpbm_cli::system_start::{recipe_script, StartedSystem};

fn repository() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn scratch(name: &str) -> PathBuf {
    let directory =
        std::env::temp_dir().join(format!("asapbench-recipe-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

fn run_verb(recipe: &str, verb: &str, environment: &[(&str, String)]) -> Output {
    let path = repository().join("systems/recipes").join(recipe);
    let script = recipe_script(&std::fs::read_to_string(&path).unwrap());
    let mut command = Command::new("bash");
    command.arg("-c").arg(script).arg(&path).arg(verb);
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("ASAPBENCH_") {
            command.env_remove(name);
        }
    }
    command
        .envs(
            environment
                .iter()
                .map(|(name, value)| (*name, value.as_str())),
        )
        .output()
        .unwrap()
}

#[test]
fn every_shipped_system_file_reads_and_its_recipe_parses_with_the_helpers() {
    let mut recipes = 0;
    for entry in std::fs::read_dir(repository().join("systems")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|extension| extension.to_str()) != Some("yaml") {
            continue;
        }
        let file = SystemFile::read(&path).unwrap_or_else(|error| panic!("{error:#}"));
        let Some(recipe) = &file.recipe else {
            continue;
        };
        let text = std::fs::read_to_string(repository().join(recipe)).unwrap();
        let output = Command::new("bash")
            .arg("-n")
            .arg("-c")
            .arg(recipe_script(&text))
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}: {}",
            recipe.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        recipes += 1;
    }
    assert_eq!(recipes, 10);
}

#[test]
fn the_backend_starts_with_the_plan_file_it_is_given_and_without_one_the_setting_is_left_out() {
    let path = repository().join("systems/asapquery-backend.yaml");
    let mut system = StartedSystem::read(&path).unwrap();
    assert!(system.takes_plan_file());
    let setting = |system: &StartedSystem| {
        system
            .environment()
            .into_iter()
            .find(|(name, _)| name == "ASAPBENCH_SETTING_PLAN_FILE")
            .map(|(_, value)| value)
    };
    assert_eq!(setting(&system), None);
    system.plan_file = Some(PathBuf::from("/run/start-plans/a/w.plan.json"));
    assert_eq!(
        setting(&system).as_deref(),
        Some("/run/start-plans/a/w.plan.json")
    );
    let victoriametrics =
        StartedSystem::read(&repository().join("systems/victoriametrics.yaml")).unwrap();
    assert!(!victoriametrics.takes_plan_file());
}

#[test]
fn the_backend_starts_with_the_data_start_it_is_given_and_without_one_the_flag_is_left_out() {
    let flags = |system: &StartedSystem| {
        system
            .environment()
            .into_iter()
            .find(|(name, _)| name == "ASAPBENCH_SERVER_FLAGS")
            .map(|(_, value)| value)
    };
    for (file, flag) in [
        (
            "systems/asapquery-backend.yaml",
            "--stream-start-ms=1767225600000",
        ),
        (
            "systems/asapdb.yaml",
            "--set=ingest.first_sample_timestamp_ms=1767225600000",
        ),
    ] {
        let mut system = StartedSystem::read(&repository().join(file)).unwrap();
        assert!(system.file.takes_data_start(), "{file}");
        assert_eq!(flags(&system).as_deref(), Some(""), "{file}");
        system.data_start_ms = Some(1_767_225_600_000);
        assert_eq!(flags(&system).as_deref(), Some(flag), "{file}");
    }
    let victoriametrics =
        StartedSystem::read(&repository().join("systems/victoriametrics.yaml")).unwrap();
    assert!(!victoriametrics.file.takes_data_start());
}

#[test]
fn a_component_on_a_public_or_wildcard_address_is_refused_before_anything_starts() {
    let file = |address: &str| {
        SystemFile::parse(&format!(
            "adapter: victoriametrics\nstarted_by: benchmark\nrecipe: systems/recipes/victoriametrics-cluster.sh\nversion: {{release: v1.154.1}}\nplacement:\n  listen_address: 127.0.0.1\n  components:\n    - machine a local -\n    - storage storage a {address} 8482 8400 8401 -\n    - insert insert a 127.0.0.1 8480 -\n    - select select a 127.0.0.1 8481 * -\n"
        ))
    };
    assert!(file("10.0.0.2").is_ok());
    for address in ["0.0.0.0", "8.8.8.8"] {
        let error = format!("{:#}", file(address).unwrap_err());
        assert!(
            error.contains("refused") && error.contains(address),
            "{error}"
        );
    }
}

fn cluster_environment(state: &Path, flag: &str) -> Vec<(&'static str, String)> {
    vec![
        ("ASAPBENCH_SYSTEM_NAME", "cluster".into()),
        ("ASAPBENCH_STATE_DIRECTORY", state.display().to_string()),
        (
            "ASAPBENCH_STATE_DIRECTORY_MARKER",
            ".asapbench-state-directory".into(),
        ),
        (
            "ASAPBENCH_DEPLOYMENT_RECORD",
            state.join("deployment.json").display().to_string(),
        ),
        (
            "ASAPBENCH_INSTALL_DIRECTORY",
            state.with_extension("install").display().to_string(),
        ),
        ("ASAPBENCH_VERSION_RELEASE", "v1.154.1".into()),
        ("ASAPBENCH_VERSION_ASSET_SHA256", "0".into()),
        ("ASAPBENCH_SETTING_TENANT", "0".into()),
        (
            "ASAPBENCH_COMPONENTS",
            "machine a local -\nstorage storage a 127.0.0.1 8482 8400 8401 -\ninsert insert a 127.0.0.1 8480 -\nselect select a 127.0.0.1 8481 * -".into(),
        ),
        ("ASAPBENCH_SERVER_FLAGS", flag.into()),
    ]
}

#[test]
fn a_cluster_flag_the_recipe_does_not_take_is_refused_before_anything_starts() {
    let directory = scratch("cluster-flags");
    let state = directory.join("state");
    for (flag, expected) in [
        (
            "select -httpListenAddr=0.0.0.0:8481",
            "sets -httpListenAddr itself",
        ),
        (
            "insert -storageNode=10.0.0.9:8400",
            "sets -storageNode itself",
        ),
        (
            "storage -storageDataPath=/x",
            "sets -storageDataPath itself",
        ),
        ("select -clusternativeListenAddr=:8401", "names an address"),
        (
            "select search.maxQueryDuration=10m",
            "is not -name or -name=value",
        ),
        (
            "vmselect -search.maxQueryDuration=10m",
            "storage, insert or select",
        ),
        ("select", "<storage | insert | select>"),
    ] {
        let output = run_verb(
            "victoriametrics-cluster.sh",
            "up",
            &cluster_environment(&state, flag),
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{flag}");
        assert!(stderr.contains(expected), "{flag}: {stderr}");
        assert!(!state.exists(), "{flag}");
    }
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn a_cluster_state_directory_the_benchmark_did_not_make_is_never_stopped() {
    let directory = scratch("cluster-guard");
    std::fs::write(directory.join("started.txt"), "local some-unit\n").unwrap();
    let output = run_verb(
        "victoriametrics-cluster.sh",
        "down",
        &cluster_environment(&directory, ""),
    );
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("was not made by the benchmark"));
    assert!(directory.join("started.txt").exists());
    let _ = std::fs::remove_dir_all(&directory);
}

#[cfg(target_os = "linux")]
#[test]
fn a_clickhouse_state_directory_the_benchmark_did_not_make_is_never_wiped() {
    let directory = scratch("clickhouse-guard");
    let state = directory.join("state");
    std::fs::create_dir_all(&state).unwrap();
    std::fs::write(state.join("keep"), "data").unwrap();
    let install = directory.join("install");
    std::fs::create_dir_all(&install).unwrap();
    std::fs::copy("/bin/true", install.join("clickhouse")).unwrap();
    let sha256 = Command::new("sha256sum")
        .arg(install.join("clickhouse"))
        .output()
        .unwrap();
    let sha256 = String::from_utf8(sha256.stdout).unwrap();
    let output = run_verb(
        "clickhouse.sh",
        "up",
        &[
            ("ASAPBENCH_SYSTEM_NAME", "clickhouse".into()),
            ("ASAPBENCH_LISTEN_ADDRESS", "127.0.0.1".into()),
            ("ASAPBENCH_PORT_HTTP", "18123".into()),
            ("ASAPBENCH_STATE_DIRECTORY", state.display().to_string()),
            (
                "ASAPBENCH_STATE_DIRECTORY_MARKER",
                ".asapbench-state-directory".into(),
            ),
            (
                "ASAPBENCH_DEPLOYMENT_RECORD",
                state.join("deployment.json").display().to_string(),
            ),
            ("ASAPBENCH_INSTALL_DIRECTORY", install.display().to_string()),
            ("ASAPBENCH_VERSION_BINARY_URL", "file:///bin/true".into()),
            (
                "ASAPBENCH_VERSION_BINARY_SHA256",
                sha256.split_whitespace().next().unwrap().to_string(),
            ),
            ("ASAPBENCH_VERSION_BASE_IMAGE", "unused@sha256:1".into()),
        ],
    );
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("was not made by the benchmark"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(state.join("keep").exists());
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn disk_bytes_are_the_given_disks_and_null_without_an_io_controller_or_a_disk() {
    let group = scratch("disk-bytes");
    let read = |disk: &str| {
        let script = recipe_script("probe() { disk_bytes \"$GROUP\" \"$DISK\" wbytes; }");
        let output = Command::new("bash")
            .args(["-c", &script, "recipe", "probe"])
            .env("GROUP", &group)
            .env("DISK", disk)
            .env("ASAPBENCH_STATE_DIRECTORY", &group)
            .env("ASAPBENCH_DEPLOYMENT_RECORD", group.join("deployment.json"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    assert_eq!(read("8:0"), "null");
    std::fs::write(
        group.join("io.stat"),
        "8:16 rbytes=1 wbytes=2 rios=1 wios=1 dbytes=0 dios=0\n8:0 rbytes=4096 wbytes=12345678901234 rios=1 wios=3 dbytes=0 dios=0\n",
    )
    .unwrap();
    assert_eq!(read("8:0"), "12345678901234");
    assert_eq!(read("253:0"), "0");
    assert_eq!(read(""), "null");
    std::fs::remove_dir_all(&group).unwrap();
}
