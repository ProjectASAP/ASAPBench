use std::time::{Duration, Instant};

use system_bench::prometheus_api::query_text_arm::{check_speed, Replay, SLOWEST_SPEED};

#[test]
fn a_replay_writes_data_time_over_the_speed_after_the_first_write() {
    let mut replay = Replay::new(20.0, 1_000);
    let started = Instant::now();
    replay.wait_until(1_000);
    assert!(started.elapsed() < Duration::from_millis(50));
    replay.wait_until(3_000);
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(100) && elapsed < Duration::from_millis(600),
        "{elapsed:?}"
    );
    replay.wait_until(2_000);
    assert!(started.elapsed() < elapsed + Duration::from_millis(50));
}

#[test]
fn a_speed_is_a_positive_number() {
    assert!(check_speed(None).is_ok());
    assert!(check_speed(Some(2.5)).is_ok());
    assert!(check_speed(Some(SLOWEST_SPEED)).is_ok());
    for speed in [0.0, -1.0, f64::NAN, f64::INFINITY, 1e-30, 0.0009] {
        assert!(check_speed(Some(speed)).is_err(), "{speed}");
    }
    let refused = check_speed(Some(1e-30)).err().unwrap().to_string();
    assert!(refused.contains("at least 0.001"), "{refused}");
}

#[test]
fn the_slowest_speed_waits_for_any_data_time_without_overflowing() {
    let longest = Duration::from_secs_f64(i64::MAX as f64 / 1e3 / SLOWEST_SPEED);
    assert!(longest > Duration::from_secs(1 << 62));
}
