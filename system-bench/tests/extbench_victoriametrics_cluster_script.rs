use std::process::Command;

fn script() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../scripts/extbench-up-victoriametrics-cluster.sh")
}

fn scratch(name: &str) -> std::path::PathBuf {
    let directory = std::env::temp_dir().join(format!(
        "extbench-victoriametrics-cluster-{name}-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

#[test]
fn the_script_parses() {
    let out = Command::new("bash")
        .arg("-n")
        .arg(script())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn only_private_listen_addresses_are_accepted() {
    for (address, accepted) in [
        ("10.0.0.2", true),
        ("172.16.4.1", true),
        ("192.168.1.9", true),
        ("127.0.0.1", true),
        ("0.0.0.0", false),
        ("8.8.8.8", false),
        ("172.32.0.1", false),
        ("10.0.0", false),
        ("", false),
        ("10.0.0.256", false),
    ] {
        let out = Command::new("bash")
            .arg(script())
            .args(["check-listen-host", address])
            .output()
            .unwrap();
        assert_eq!(out.status.success(), accepted, "{address}");
    }
}

#[test]
fn a_layout_with_a_public_or_wildcard_address_is_refused_before_anything_starts() {
    let directory = scratch("refused");
    for address in ["0.0.0.0", "8.8.8.8"] {
        let layout = directory.join("layout.txt");
        std::fs::write(
            &layout,
            format!(
                "machine a local -\nstorage storage a {address} 8482 8400 8401 -\ninsert insert a 127.0.0.1 8480 -\nselect select a 127.0.0.1 8481 * -\n"
            ),
        )
        .unwrap();
        let state = directory.join("state");
        let out = Command::new("bash")
            .arg(script())
            .arg("up")
            .arg(&layout)
            .arg(&state)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success());
        assert!(
            stderr.contains("refused") && stderr.contains(address),
            "{stderr}"
        );
        assert!(!state.exists());
    }
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn a_state_dir_the_script_did_not_make_is_never_stopped_or_wiped() {
    let directory = scratch("guard");
    std::fs::write(directory.join("started.txt"), "local some-unit\n").unwrap();
    let out = Command::new("bash")
        .arg(script())
        .arg("down")
        .arg(&directory)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("was not made by this script"));
    assert!(directory.join("started.txt").exists());
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn a_flag_line_the_script_does_not_take_is_refused_before_anything_starts() {
    let directory = scratch("flags");
    for (flag_line, expected) in [
        (
            "flag select -httpListenAddr=0.0.0.0:8481",
            "sets -httpListenAddr itself",
        ),
        (
            "flag insert -storageNode=10.0.0.9:8400",
            "sets -storageNode itself",
        ),
        (
            "flag storage -retentionPeriod=1d",
            "sets -retentionPeriod itself",
        ),
        (
            "flag select -clusternativeListenAddr=:8401",
            "names an address",
        ),
        (
            "flag select search.maxQueryDuration=10m",
            "is not -name or -name=value",
        ),
        (
            "flag vmselect -search.maxQueryDuration=10m",
            "storage, insert or select",
        ),
        ("flag select", "flag <storage | insert | select>"),
    ] {
        let layout = directory.join("layout.txt");
        std::fs::write(
            &layout,
            format!(
                "machine a local -\nstorage storage a 127.0.0.1 8482 8400 8401 -\ninsert insert a 127.0.0.1 8480 -\nselect select a 127.0.0.1 8481 * -\n{flag_line}\n"
            ),
        )
        .unwrap();
        let state = directory.join("state");
        let out = Command::new("bash")
            .arg(script())
            .arg("up")
            .arg(&layout)
            .arg(&state)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{flag_line}");
        assert!(stderr.contains(expected), "{flag_line}: {stderr}");
        assert!(!state.exists(), "{flag_line}");
    }
    let _ = std::fs::remove_dir_all(&directory);
}
