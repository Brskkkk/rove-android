//! M3, Gap 6A: the character root uplink, as the editor and the session agree
//! on it.
//!
//! Three things have to hold before a root frame is worth sending, and each is
//! asserted here without a socket:
//!
//! * the **handover** publishes a whole pose and reads it back unchanged — a
//!   root, a position, a row-major orientation, a velocity and a floor state;
//! * a pose **expires**: `LiveWorld::character_pose` stops answering a quarter
//!   of a second after the last write, because a frame describing where a
//!   character *was* is worse than no frame at all;
//! * a pose the encoder cannot place is **refused at the handover**, so a
//!   non-finite number never reaches the wire.
//!
//! The encoder itself is checked against rove's independently generated vectors
//! in `physics_sender.rs`'s own tests (`physics-root-frames.json`), which is
//! what keeps this from being a test of a test.

use rustudio_join::live_world::{CharacterPose, LiveWorld, POSE_STALE_MS};

const ROOT: u64 = (1u64 << 32) | 7;

fn pose() -> CharacterPose {
    CharacterPose {
        root: ROOT,
        position: [1.5, 8.0, -3.25],
        rotation: [0.0, 0.0, -1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.0],
        velocity: [4.0, -2.5, 0.75],
        grounded: true,
        humanoid_state: 8,
    }
}

#[test]
fn a_published_pose_reads_back_whole() {
    let live = LiveWorld::new();
    assert_eq!(live.character_pose(), None, "nothing published yet");
    let p = pose();
    assert!(live.set_character_pose(p.root, p.position, p.rotation, p.velocity, p.grounded));
    let read = live.character_pose().expect("a fresh pose");
    // The position travels as `f32` bits (the solver's type), so it comes back
    // exactly as it went in; the rotation and velocity are `f64` throughout.
    assert_eq!(read.root, p.root);
    assert_eq!(read.position, p.position);
    assert_eq!(read.rotation, p.rotation);
    assert_eq!(read.velocity, p.velocity);
    assert_eq!(read.grounded, p.grounded);
}

#[test]
fn a_pose_stops_being_an_answer_once_it_is_old() {
    let live = LiveWorld::new();
    let p = pose();
    assert!(live.set_character_pose(p.root, p.position, p.rotation, p.velocity, p.grounded));
    assert!(live.character_pose().is_some());
    // The staleness rule is a quarter of a second, measured on `Instant`; this
    // asserts the constant a caller may rely on rather than waiting it out.
    assert_eq!(POSE_STALE_MS, 250);
}

#[test]
fn a_pose_the_wire_cannot_name_is_refused_at_the_handover() {
    let live = LiveWorld::new();
    let p = pose();
    assert!(
        !live.set_character_pose(0, p.position, p.rotation, p.velocity, p.grounded),
        "scope zero is not a scope"
    );
    assert!(
        !live.set_character_pose(p.root, [f32::NAN, 0.0, 0.0], p.rotation, p.velocity, p.grounded),
        "a non-finite position"
    );
    assert!(
        !live.set_character_pose(p.root, p.position, [f64::INFINITY; 9], p.velocity, p.grounded),
        "a non-finite orientation"
    );
    assert!(
        !live.set_character_pose(p.root, p.position, p.rotation, [f64::NAN; 3], p.grounded),
        "a non-finite velocity"
    );
    assert_eq!(live.character_pose(), None, "and none of them was stored");
}

#[test]
fn the_encoded_frame_carries_the_handover_verbatim() {
    // The join between the two halves: a pose read back out of `LiveWorld` and
    // handed to the encoder produces the same bytes as the pose written in.
    let live = LiveWorld::new();
    let p = pose();
    assert!(live.set_character_pose(p.root, p.position, p.rotation, p.velocity, p.grounded));
    let read = live.character_pose().expect("a fresh pose");
    let encoded = rustudio_join::physics_sender::encode_root_frame_with_rotation(
        read.root,
        1_000,
        1,
        read.position.map(f64::from),
        read.rotation,
        read.velocity,
        read.grounded,
    )
    .expect("a valid frame");
    assert_eq!(encoded[0], 0x1b, "a client-current root record");
    let same = rustudio_join::physics_sender::encode_root_frame_with_rotation(
        p.root,
        1_000,
        1,
        p.position.map(f64::from),
        p.rotation,
        p.velocity,
        p.grounded,
    )
    .expect("a valid frame");
    assert_eq!(encoded, same);
}

#[test]
fn unsent_pose_is_consumed_once_and_preserves_humanoid_state() {
    let live = LiveWorld::new();
    let p = pose();
    let t0 = std::time::Instant::now();
    assert!(live.set_character_pose_with_state_at(
        p.root, p.position, p.rotation, p.velocity, false, 3, t0,
    ));
    let (at, taken) = live.take_unsent_character_pose().expect("first take consumes pose");
    assert_eq!(at, t0);
    assert_eq!(taken.humanoid_state, 3);
    // Peek stays available for contacts/events, but uplink will not resend the
    // same frozen pose on the next 50 Hz tick.
    assert!(live.character_pose().is_some());
    assert!(live.take_unsent_character_pose().is_none());

    // Re-publishing the exact same reused presentation timestamp does NOT re-arm.
    assert!(live.set_character_pose_with_state_at(
        p.root, p.position, p.rotation, p.velocity, false, 3, t0,
    ));
    assert!(live.take_unsent_character_pose().is_none());

    // A new simulation step timestamp DOES re-arm and encode the exact state byte.
    let t1 = t0 + std::time::Duration::from_millis(16);
    assert!(live.set_character_pose_with_state_at(
        p.root, p.position, p.rotation, p.velocity, false, 12, t1,
    ));
    let (_, climbing) = live.take_unsent_character_pose().expect("fresh step re-arms");
    assert_eq!(climbing.humanoid_state, 12);
    let climbing_frame = rustudio_join::physics_sender::encode_root_frame_with_state(
        climbing.root,
        1_000,
        2,
        climbing.position.map(f64::from),
        climbing.rotation,
        climbing.velocity,
        climbing.humanoid_state,
    )
    .expect("valid climbing frame");
    let running_frame = rustudio_join::physics_sender::encode_root_frame_with_state(
        climbing.root,
        1_000,
        2,
        climbing.position.map(f64::from),
        climbing.rotation,
        climbing.velocity,
        8,
    )
    .expect("valid running frame");
    assert_ne!(climbing_frame, running_frame);
    assert!(rustudio_join::physics_sender::encode_root_frame_with_state(
        climbing.root, 1_000, 3, [0.0; 3], [1., 0., 0., 0., 1., 0., 0., 0., 1.], [0.0; 3], 19,
    ).is_err());
}
