use super::*;
use crate::watcher::{Heartbeat, WatcherHealth};

#[test]
fn healthz_passes_before_the_watcher_starts() {
    let hb = Heartbeat::new(600);
    assert_eq!(hb.check(1_000_000), WatcherHealth::NotStarted);
    assert!(healthz_for(hb.check(1_000_000)).is_ok());
}

#[test]
fn healthz_passes_while_the_watcher_beats() {
    let hb = Heartbeat::new(600);
    hb.beat_at(1_000_000);
    assert_eq!(
        hb.check(1_000_600),
        WatcherHealth::Healthy { age_secs: 600 }
    );
    assert!(healthz_for(hb.check(1_000_600)).is_ok());
}

#[test]
fn healthz_fails_once_the_watcher_goes_stale() {
    let hb = Heartbeat::new(600);
    hb.beat_at(1_000_000);
    let health = hb.check(1_000_601);
    assert_eq!(
        health,
        WatcherHealth::Stale {
            age_secs: 601,
            limit_secs: 600
        }
    );
    let (status, Json(body)) = healthz_for(health).unwrap_err();
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["status"], "error");
    assert!(body["message"].as_str().unwrap().contains("601s"));

    // A beat brings it back.
    hb.beat_at(1_000_601);
    assert!(healthz_for(hb.check(1_000_602)).is_ok());
}

#[test]
fn a_zero_limit_turns_the_check_off() {
    let hb = Heartbeat::new(0);
    hb.beat_at(1);
    assert_eq!(hb.check(1_000_000), WatcherHealth::Unchecked);
    assert!(healthz_for(hb.check(1_000_000)).is_ok());
}

#[test]
fn the_limit_is_raised_to_cover_the_longest_stage_but_not_when_off() {
    let hb = Heartbeat::new(60);
    assert_eq!(
        hb.raise_stale_after_to(std::time::Duration::from_secs(360)),
        360
    );
    assert_eq!(hb.stale_after_secs(), 360);
    // Already above the floor: unchanged.
    assert_eq!(
        hb.raise_stale_after_to(std::time::Duration::from_secs(100)),
        360
    );

    let off = Heartbeat::new(0);
    assert_eq!(
        off.raise_stale_after_to(std::time::Duration::from_secs(360)),
        0
    );
}
