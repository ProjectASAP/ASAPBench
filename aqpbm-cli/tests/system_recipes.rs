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
    for (file, other_flags, all_flags) in [
        (
            "systems/asapquery-backend.yaml",
            "",
            "--stream-start-ms=1767225600000",
        ),
        (
            "systems/asapdb.yaml",
            "--set=ingest.allowed_lateness_ms=0\n--set=query.result_cache_max_bytes=268435456",
            "--set=ingest.first_sample_timestamp_ms=1767225600000\n--set=ingest.allowed_lateness_ms=0\n--set=query.result_cache_max_bytes=268435456",
        ),
    ] {
        let mut system = StartedSystem::read(&repository().join(file)).unwrap();
        assert!(system.file.takes_data_start(), "{file}");
        assert_eq!(flags(&system).as_deref(), Some(other_flags), "{file}");
        system.data_start_ms = Some(1_767_225_600_000);
        assert_eq!(flags(&system).as_deref(), Some(all_flags), "{file}");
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

/// Runs the backend recipe's `up` with a `docker` that only records the arguments of `docker run` and then fails.
/// Returns those arguments (none when the recipe refused before) and what the recipe wrote to stderr.
fn backend_run_arguments(
    directory: &Path,
    server_program: &str,
    settings: &[(&'static str, &str)],
) -> (Option<Vec<String>>, String) {
    let _ = std::fs::remove_dir_all(directory);
    let (source, release, programs) = (
        directory.join("install/source"),
        directory.join("install/target/release"),
        directory.join("bin"),
    );
    for new in [&source, &release, &programs] {
        std::fs::create_dir_all(new).unwrap();
    }
    let bash = |script: &str| {
        let output = Command::new("bash")
            .args(["-euc", script])
            .current_dir(directory)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    let server = server_program.split(' ').next().unwrap();
    let commit = bash(&format!(
        "git init -q install/source
        git -C install/source -c user.name=a -c user.email=a@b commit -q --allow-empty -m a
        commit=$(git -C install/source rev-parse HEAD)
        echo \"commit $commit\" > install/build.txt
        for program in planner {server}; do
          echo \"$program\" > install/target/release/$program
          chmod +x install/target/release/$program
          echo \"${{program}}_sha256 $(sha256sum install/target/release/$program | cut -d' ' -f1)\" >> install/build.txt
        done
        echo '{{}}' > w.plan.json
        printf '%s\\n' '#!/bin/sh' '[ \"$1\" = run ] || exit 0' 'printf \"%s\\n\" \"$@\" > {0}/run.txt' 'exit 1' > bin/docker
        chmod +x bin/docker
        echo $commit",
        directory.display()
    ));
    let path = format!(
        "{}:{}",
        programs.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let state = directory.join("state");
    let mut environment: Vec<(&str, String)> = vec![
        ("PATH", path),
        ("ASAPBENCH_SYSTEM_NAME", "backend".into()),
        ("ASAPBENCH_LISTEN_ADDRESS", "127.0.0.1".into()),
        ("ASAPBENCH_PORT_HTTP", "18089".into()),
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
            directory.join("install").display().to_string(),
        ),
        ("ASAPBENCH_VERSION_REPOSITORY", "unused".into()),
        ("ASAPBENCH_VERSION_COMMIT", commit),
        ("ASAPBENCH_VERSION_BASE_IMAGE", "image@sha256:1".into()),
        (
            "ASAPBENCH_SETTING_PLAN_FILE",
            directory.join("w.plan.json").display().to_string(),
        ),
        ("ASAPBENCH_SETTING_PLANNER_COMMAND", "planner plan".into()),
        ("ASAPBENCH_SETTING_SERVER_PROGRAM", server_program.into()),
    ];
    environment.extend(
        settings
            .iter()
            .map(|(name, value)| (*name, value.to_string())),
    );
    let output = run_verb("asapquery-backend.sh", "up", &environment);
    assert!(!output.status.success());
    let arguments = std::fs::read_to_string(directory.join("run.txt"))
        .ok()
        .map(|text| text.lines().map(str::to_string).collect());
    (
        arguments,
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

const NO_FORWARD: &str = "ASAPBENCH_SETTING_NO_FORWARD";
const PROMETHEUS_URL: &str = "ASAPBENCH_SETTING_PROMETHEUS_URL";
const RAW_STORE_URL: &str = "ASAPBENCH_SETTING_RAW_STORE_URL";
const SERVER_FLAGS: &str = "ASAPBENCH_SERVER_FLAGS";

#[test]
fn both_forms_of_the_backends_server_get_where_queries_are_forwarded_to() {
    let directory = scratch("backend-arguments");
    let address = ["--plan", "/plan.json", "--listen", "127.0.0.1:18089"];
    let none: &[(&'static str, &str)] = &[];
    let prometheus: &[_] = &[(NO_FORWARD, "false"), (PROMETHEUS_URL, "http://p")];
    let raw_store: &[_] = &[(NO_FORWARD, "false"), (RAW_STORE_URL, "http://r")];
    let existing = |kind: &str, url: &str, through: &str| {
        format!("existing_database={{type: {kind}, url: \"{url}\", ingest_through: {through}}}")
    };
    let to_prometheus = existing("prometheus", "http://p", "existing_database");
    let to_raw_store = existing("victoriametrics", "http://r", "asapdb");
    for (program, settings, expected) in [
        (
            "data_plane",
            none,
            vec!["--view-dir", "/views", "--no-forward"],
        ),
        (
            "data_plane",
            prometheus,
            vec!["--view-dir", "/views", "--prometheus-url", "http://p"],
        ),
        (
            "data_plane",
            raw_store,
            vec!["--view-dir", "/views", "--raw-store-url", "http://r"],
        ),
        ("asapdb serve", none, vec!["serve", "--data-dir", "/views"]),
        (
            "asapdb serve",
            prometheus,
            vec!["serve", "--data-dir", "/views", "--set", &to_prometheus],
        ),
        (
            "asapdb serve",
            raw_store,
            vec!["serve", "--data-dir", "/views", "--set", &to_raw_store],
        ),
    ] {
        let (arguments, stderr) = backend_run_arguments(&directory, program, settings);
        let arguments = arguments.unwrap_or_else(|| panic!("{program} {settings:?}: {stderr}"));
        let server = format!("/usr/local/bin/{}", program.split(' ').next().unwrap());
        let image = arguments
            .iter()
            .position(|argument| argument == "image@sha256:1")
            .unwrap();
        assert_eq!(arguments[image + 1], server);
        assert_eq!(
            arguments[image + 2..],
            [expected, address.to_vec()].concat(),
            "{program} {settings:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn the_backend_refuses_settings_that_do_not_say_where_queries_go_or_that_contradict_its_record() {
    let directory = scratch("backend-refusals");
    let one_url = "needs one of settings.prometheus_url and settings.raw_store_url";
    for program in ["data_plane", "asapdb serve"] {
        for (settings, expected) in [
            (vec![(NO_FORWARD, "false")], one_url),
            (
                vec![
                    (NO_FORWARD, "false"),
                    (PROMETHEUS_URL, "http://p"),
                    (RAW_STORE_URL, "http://r"),
                ],
                one_url,
            ),
            (
                vec![(PROMETHEUS_URL, "http://p")],
                "need settings.no_forward",
            ),
            (vec![(SERVER_FLAGS, "--listen=0.0.0.0:1")], "--listen"),
        ] {
            let (arguments, stderr) = backend_run_arguments(&directory, program, &settings);
            assert_eq!(arguments, None, "{program} {settings:?}");
            assert!(
                stderr.contains(expected),
                "{program} {settings:?}: {stderr}"
            );
        }
    }
    for flags in [
        "--config=/c.yaml",
        "--config\n/c.yaml",
        "--set=existing_database={type: prometheus, url: http://p}",
        "--set\nexisting_database.url=http://p",
        "--set=listen.http=0.0.0.0:1",
        "--set=storage.data_dir=/x",
        "--set=storage={data_dir: /x}",
    ] {
        let (arguments, stderr) =
            backend_run_arguments(&directory, "asapdb serve", &[(SERVER_FLAGS, flags)]);
        assert_eq!(arguments, None, "{flags}");
        assert!(stderr.contains("sets what the recipe sets"), "{stderr}");
    }
    let flags = "--set=ingest.first_sample_timestamp_ms=5\n--set\nthreads.ingest=8";
    let (arguments, stderr) =
        backend_run_arguments(&directory, "asapdb serve", &[(SERVER_FLAGS, flags)]);
    let arguments = arguments.unwrap_or_else(|| panic!("{stderr}"));
    assert_eq!(
        arguments[arguments.len() - 3..],
        flags.lines().collect::<Vec<_>>()
    );
    let _ = std::fs::remove_dir_all(&directory);
}

/// Runs a line of shell after the recipes' helpers, with `findmnt` saying that every directory is on a disk of this
/// host. Returns the disk and the output; `None` on a host that shows no whole disk.
#[cfg(target_os = "linux")]
fn on_a_disk(name: &str, line: &str, environment: &[(&str, &str)]) -> Option<(String, Output)> {
    use std::os::unix::fs::PermissionsExt;
    let device = std::fs::read_dir("/sys/dev/block")
        .ok()?
        .flatten()
        .find(|device| {
            !device.path().join("partition").exists()
                && Path::new("/dev/block").join(device.file_name()).exists()
        })?
        .file_name()
        .into_string()
        .unwrap();
    let directory = scratch(name);
    let findmnt = directory.join("findmnt");
    std::fs::write(&findmnt, format!("#!/bin/sh\necho '  {device} '\n")).unwrap();
    std::fs::set_permissions(&findmnt, std::fs::Permissions::from_mode(0o755)).unwrap();
    let output = Command::new("bash")
        .args([
            "-c",
            &recipe_script(&format!("probe() {{ {line}; }}")),
            "recipe",
            "probe",
        ])
        .env(
            "PATH",
            format!("{}:{}", directory.display(), std::env::var("PATH").unwrap()),
        )
        .env("ASAPBENCH_STATE_DIRECTORY", &directory)
        .env(
            "ASAPBENCH_DEPLOYMENT_RECORD",
            directory.join("deployment.json"),
        )
        .envs(environment.iter().copied())
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&directory);
    Some((device, output))
}

#[cfg(target_os = "linux")]
#[test]
fn the_disk_of_a_directory_is_a_device_number_without_the_padding_of_findmnt() {
    if let Some((device, output)) = on_a_disk("disk-of", "disk_of /", &[]) {
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim_end(), device);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn disk_limits_become_docker_arguments_for_the_disk_of_the_data() {
    let line = "container_disk_limit_arguments /; printf '%s\\n' ${disk_limit_arguments[@]+\"${disk_limit_arguments[@]}\"}";
    let run = |read: &str, write: &str| {
        on_a_disk(
            "disk-limits",
            line,
            &[
                ("ASAPBENCH_DISK_READ_LIMIT", read),
                ("ASAPBENCH_DISK_WRITE_LIMIT", write),
            ],
        )
    };
    let Some((device, both)) = run("50m", "1024") else {
        return;
    };
    let device = std::fs::canonicalize(Path::new("/dev/block").join(device)).unwrap();
    let device = device.display();
    assert_eq!(
        String::from_utf8_lossy(&both.stdout),
        format!("--device-read-bps\n{device}:52428800\n--device-write-bps\n{device}:1024\n")
    );
    assert_eq!(run("", "").unwrap().1.stdout, b"\n");
    let wrong = run("fast", "").unwrap().1;
    assert!(!wrong.status.success());
    assert!(String::from_utf8_lossy(&wrong.stderr).contains("disk read limit fast"));
}

#[test]
fn the_applied_disk_limits_are_read_from_the_control_group() {
    let group = scratch("io-max");
    let read = |limit: &str| {
        let script = recipe_script(&format!(
            "probe() {{ cgroup_disk_limit \"$GROUP\" {limit}; }}"
        ));
        let output = Command::new("bash")
            .args(["-c", &script, "recipe", "probe"])
            .env("GROUP", &group)
            .env("ASAPBENCH_STATE_DIRECTORY", &group)
            .env("ASAPBENCH_DEPLOYMENT_RECORD", group.join("deployment.json"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    };
    assert_eq!(read("wbps"), "");
    std::fs::write(
        group.join("io.max"),
        "8:0 rbps=max wbps=52428800 riops=max wiops=max\n",
    )
    .unwrap();
    assert_eq!(read("wbps"), "52428800");
    assert_eq!(read("rbps"), "");
    let _ = std::fs::remove_dir_all(&group);
}
