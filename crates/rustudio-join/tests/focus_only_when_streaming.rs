//! Focus is opt-in via `ROVE_SEND_FOCUS` (matching upstream `rove`), and even
//! when opted in, only sessions with a received region queue it.
//! These tests use explicit policies rather than racing on process environment.

use rustudio_join::session::{Outbound, Session, FOCUS_RADIUS_STUDS, FOCUS_TIMEOUT_MS, REPLICATION_APPLICATION, REPLICATION_CHANNEL};

// The upstream wire encoder sends a StreamRegion::Id rather than raw world
// coordinates. Verify the complete packet, including its end-of-items marker,
// independently of the encoder's own round-trip tests.
fn assert_focus_packet(payload: &[u8], expected_id: u32, cell: [i32; 3]) {
    assert_eq!(&payload[..2], &[131, 26]);
    assert_eq!(u32::from_le_bytes(payload[2..6].try_into().unwrap()), expected_id);
    let wide = cell.iter().any(|&v| !(i8::MIN as i32..=i8::MAX as i32).contains(&v));
    assert_eq!(payload[6], u8::from(wide));
    let mut at = 7;
    for expected in cell {
        let actual = if wide {
            let value = i32::from_le_bytes(payload[at..at + 4].try_into().unwrap());
            at += 4;
            value
        } else {
            let value = payload[at] as i8 as i32;
            at += 1;
            value
        };
        assert_eq!(actual, expected);
    }
    assert_eq!(i32::from_le_bytes(payload[at..at + 4].try_into().unwrap()), FOCUS_RADIUS_STUDS as i32);
    at += 4;
    assert_eq!(f32::from_le_bytes(payload[at..at + 4].try_into().unwrap()), -1.0);
    at += 4;
    assert_eq!(&payload[at..at + 2], &[0, 0]);
    at += 2;
    assert_eq!(u32::from_le_bytes(payload[at..at + 4].try_into().unwrap()), FOCUS_TIMEOUT_MS);
    at += 4;
    assert_eq!(&payload[at..], &[0]);
}

#[test]
fn focus_is_disabled_by_default_without_environment() {
    // Isolate the environment from the rest of the parallel test process.
    const CHILD: &str = "ROVE_FOCUS_DEFAULT_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        assert!(std::env::var_os("ROVE_SEND_FOCUS").is_none());
        let mut session = Session::new();
        session.note_regions_for_test(&[serde_json::json!({"coordinate": [0, 0, 0]})]);
        assert!(session.streamer_seen);
        assert_eq!(session.regions, 1);
        assert_eq!(session.focus_sent, 0);
        assert!(session.outbound.is_empty());
    } else {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "focus_is_disabled_by_default_without_environment"])
            .env(CHILD, "1")
            .env_remove("ROVE_SEND_FOCUS")
            .status()
            .unwrap();
        assert!(status.success());
    }
}

#[test]
fn focus_can_be_opted_in_via_environment() {
    const CHILD: &str = "ROVE_FOCUS_OPT_IN_TEST_CHILD";
    if std::env::var_os(CHILD).is_some() {
        assert!(std::env::var_os("ROVE_SEND_FOCUS").is_some());
        let mut session = Session::new();
        session.note_regions_for_test(&[serde_json::json!({"coordinate": [0, 0, 0]})]);
        assert_eq!(session.focus_sent, 1);
        assert_eq!(session.outbound.len(), 1);
    } else {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "focus_can_be_opted_in_via_environment"])
            .env(CHILD, "1")
            .env("ROVE_SEND_FOCUS", "1")
            .status()
            .unwrap();
        assert!(status.success());
    }
}

#[test]
fn focus_disabled_even_after_region_and_forced_requests() {
    let mut session = Session::with_focus_enabled(false);
    session.note_regions_for_test(&[serde_json::json!({"coordinate": [0, 0, 0]})]);
    assert!(session.streamer_seen);
    assert_eq!(session.regions, 1);
    assert!(!session.refocus(Some([0.0, 5.0, 0.0])));
    assert!(!session.request_focus([64.0, 5.0, 0.0], true));
    assert!(!session.refocus(None));
    assert_eq!(session.focus_sent, 0);
    assert!(session.outbound.is_empty());
}

#[test]
fn opt_in_still_requires_a_region() {
    let mut session = Session::with_focus_enabled(true);
    assert!(!session.refocus(Some([0.0, 5.0, 0.0])));
    assert!(!session.request_focus([0.0, 5.0, 0.0], true));
    assert_eq!(session.focus_sent, 0);
    assert!(session.outbound.is_empty());
}

#[test]
fn stationary_editor_position_does_not_prevent_timeout_refresh() {
    use rustudio_join::session::FOCUS_REFRESH;
    use std::time::{Duration, Instant};

    let mut session = Session::with_focus_enabled(true);
    session.note_regions_for_test(&[serde_json::json!({"coordinate": [0, 0, 0]})]);
    assert!(!session.refocus(Some([33.0, 32.0, 32.0])));
    assert_eq!(session.focus_sent, 1);
    session.focus_at = Some(Instant::now() - FOCUS_REFRESH - Duration::from_millis(1));
    assert!(session.refocus(Some([34.0, 32.0, 32.0])));
    assert_eq!(session.focus_sent, 2);
    assert_eq!(session.focus_last_sent, Some([34.0, 32.0, 32.0]));
    assert!(!session.refocus(Some([34.0, 32.0, 32.0])));
    assert_eq!(session.focus_sent, 2, "no refresh flood before the next deadline");
    let Outbound::Reply(REPLICATION_APPLICATION, REPLICATION_CHANNEL, payload) = session.outbound.last().unwrap() else { panic!("focus packet"); };
    // 34 studs remains in cell zero, but the timeout still sends a refresh.
    assert_focus_packet(payload, 2, [0, 0, 0]);
}

#[test]
fn opt_in_region_queues_focus_and_editor_can_refocus() {
    let mut session = Session::with_focus_enabled(true);
    session.note_regions_for_test(&[serde_json::json!({"coordinate": [3, -4, 5]})]);
    assert!(session.streamer_seen);
    assert_eq!(session.focus_position, Some([224.0, -224.0, 352.0]));
    assert_eq!(session.focus_sent, 1);
    let [Outbound::Reply(REPLICATION_APPLICATION, REPLICATION_CHANNEL, payload)] = session.outbound.as_slice() else { panic!("one focus packet"); };
    assert_focus_packet(payload, 1, [3, -4, 5]);
    assert!(!session.refocus(Some([224.0, -224.0, 352.0])));
    assert!(session.refocus(Some([320.0, -224.0, 352.0])));
    assert_eq!(session.focus_sent, 2);
    assert_eq!(session.outbound.len(), 2);
    let Outbound::Reply(REPLICATION_APPLICATION, REPLICATION_CHANNEL, payload) = session.outbound.last().unwrap() else { panic!("focus packet"); };
    assert_focus_packet(payload, 2, [5, -4, 5]);
}

#[test]
fn large_and_negative_positions_use_wide_stream_region_ids() {
    let mut session = Session::with_focus_enabled(true);
    session.note_regions_for_test(&[serde_json::json!({"coordinate": [0, 0, 0]})]);
    assert!(session.request_focus([8192.0, -8256.0, -0.5], true));
    let Outbound::Reply(REPLICATION_APPLICATION, REPLICATION_CHANNEL, payload) = session.outbound.last().unwrap() else { panic!("focus packet"); };
    assert_focus_packet(payload, 2, [128, -129, -1]);
}
